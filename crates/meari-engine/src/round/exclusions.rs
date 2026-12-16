use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use meari_core::daemon::{FilterContext, FilterDecision, PathFilter};
use meari_core::model::{EntryKey, NodeSnapshot, join_rel_path};
use meari_core::names::{NameProblem, NameRules, check_name};

use crate::local::scan::{ExcludeReason, ExcludedEntry};
use crate::local::temporary::is_engine_temporary_name;

/// Reason an entry was excluded or skipped during round planning or apply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkipReason {
    /// Local and remote state could not be safely reconciled.
    Undecidable,
    /// The local file or directory could not be read.
    Unreadable,
    /// The entry is a symbolic link, which Meari does not sync.
    Symlink,
    /// The local entry changed between scanning and applying.
    ChangedBeforeApply,
    /// The entry name violates cross-platform or local naming rules.
    InvalidName(NameProblem),
    /// Another sibling differs only by ASCII/Unicode case.
    CaseCollision,
    /// The file exceeds the configured maximum sync size.
    FileTooLarge {
        /// Actual file size in bytes.
        size: u64,
        /// Configured maximum size limit in bytes.
        limit: u64,
    },
    /// An I/O error prevented scanning or applying the entry.
    Io(String),
    /// A download that cancellation stopped before its file was placed (M3).
    Cancelled,
    /// A key the caller left out of this round with `RoundControl::deferred` (M3).
    Deferred,
    /// A conflict copy name matched an exclusion rule or built-in filter, so the conflict is held.
    ConflictCopyExcluded,
}

/// An entry skipped during a round along with its [`SkipReason`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedEntry {
    /// Relative key of the skipped entry.
    pub key: EntryKey,
    /// Why the entry was skipped.
    pub reason: SkipReason,
}

/// Inputs used to compute the round's shared exclusion set across all three sides.
#[derive(Clone, Copy)]
pub struct ExclusionInput<'a> {
    /// Identifier of the vault being planned.
    pub vault_id: &'a str,
    /// Entries already excluded during local filesystem scanning.
    pub local_excluded: &'a [ExcludedEntry],
    /// Local snapshots from the current scan.
    pub local: &'a [NodeSnapshot],
    /// Base snapshots from the local state index.
    pub base: &'a [NodeSnapshot],
    /// Remote snapshots from the fetched manifest.
    pub remote: &'a [NodeSnapshot],
    /// Vault path filter combining built-in and user exclusion rules.
    pub filter: &'a dyn PathFilter,
    /// Naming rules enforced for the current platform and vault.
    pub rules: NameRules,
}

impl fmt::Debug for ExclusionInput<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExclusionInput")
            .field("vault_id", &self.vault_id)
            .field("local_excluded", &self.local_excluded)
            .field("local", &self.local)
            .field("base", &self.base)
            .field("remote", &self.remote)
            .field("rules", &self.rules)
            .finish_non_exhaustive()
    }
}

/// Computed set of excluded keys and recorded [`SkippedEntry`] diagnostics for a round.
pub struct Exclusions {
    keys: BTreeSet<EntryKey>,
    /// Entries skipped during exclusion evaluation.
    pub skipped: Vec<SkippedEntry>,
}

impl fmt::Debug for Exclusions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Exclusions")
            .field("keys", &self.keys)
            .field("skipped", &self.skipped)
            .finish()
    }
}

impl Exclusions {
    pub(crate) fn keys(&self) -> &BTreeSet<EntryKey> {
        &self.keys
    }

    pub(crate) fn extend_keys(&mut self, extra: impl IntoIterator<Item = EntryKey>) {
        self.keys.extend(extra);
    }

    /// Checks the key and each ancestor directory against the shared exclusion set.
    pub fn excludes(&self, key: &EntryKey) -> bool {
        contains_key_or_ancestor(&self.keys, key)
    }

    pub(crate) fn add_deferred(
        &mut self,
        deferred: &BTreeSet<EntryKey>,
        sides: [&[NodeSnapshot]; 3],
    ) -> BTreeSet<EntryKey> {
        if deferred.is_empty() {
            return BTreeSet::new();
        }
        let mut keys = deferred.clone();
        // Borrow keys while scanning all three sides, even when only one key is deferred (M3-h).
        let deferred_keys = borrowed_keys(deferred);
        for entry in sides.into_iter().flatten() {
            if contains_snapshot_or_ancestor(&deferred_keys, entry) {
                keys.insert(entry.key());
            }
        }
        keys.retain(|key| !self.excludes(key));
        self.keys.extend(deferred.iter().cloned());
        keys
    }

    /// Keeps the eligible snapshots in their original order.
    pub fn retain(&self, entries: &[NodeSnapshot]) -> Vec<NodeSnapshot> {
        entries
            .iter()
            .filter(|entry| !self.excludes(&entry.key()))
            .cloned()
            .collect()
    }

    pub(crate) fn eligible(&self) -> impl Fn(&NodeSnapshot) -> bool + '_ {
        // Borrow the exclusion keys once to avoid building a key for each snapshot (M3-h).
        let keys = borrowed_keys(&self.keys);
        move |entry| !contains_snapshot_or_ancestor(&keys, entry)
    }
}

fn borrowed_keys(keys: &BTreeSet<EntryKey>) -> BTreeSet<(&str, &str)> {
    keys.iter()
        .map(|key| (key.parent_dir.as_str(), key.name.as_str()))
        .collect()
}

fn contains_snapshot_or_ancestor(keys: &BTreeSet<(&str, &str)>, entry: &NodeSnapshot) -> bool {
    keys.contains(&(entry.parent_dir.as_str(), entry.name.as_str()))
        || ancestors(&entry.parent_dir).any(|key| keys.contains(&key))
}

fn contains_key_or_ancestor(keys: &BTreeSet<EntryKey>, key: &EntryKey) -> bool {
    keys.contains(key)
        || ancestors(&key.parent_dir)
            .any(|(parent, name)| keys.contains(&EntryKey::new(parent, name)))
}

fn ancestors(parent_dir: &str) -> impl Iterator<Item = (&str, &str)> {
    let first = (!parent_dir.is_empty()).then_some(parent_dir);
    std::iter::successors(first, |path| {
        path.rsplit_once('/').map(|(parent, _)| parent)
    })
    .map(|path| path.rsplit_once('/').unwrap_or(("", path)))
}

/// Collects exclusions to apply to all three sides before planning.
pub fn exclusions(input: ExclusionInput<'_>) -> Exclusions {
    let mut filtered_keys = input
        .local_excluded
        .iter()
        .filter(|entry| {
            matches!(
                entry.reason,
                ExcludeReason::Filtered(_) | ExcludeReason::EngineTemporary
            )
        })
        .map(|entry| entry.key.clone())
        .collect::<BTreeSet<_>>();
    let mut skipped = local_skips(input.local_excluded);
    collect_filtered_keys(input, &mut filtered_keys);
    collect_invalid_names(input.remote, input.rules, &filtered_keys, &mut skipped);
    if input.rules == NameRules::Windows {
        collect_case_collisions(input.remote, &filtered_keys, &mut skipped);
    }
    let mut keys = input
        .local_excluded
        .iter()
        .map(|entry| entry.key.clone())
        .collect::<BTreeSet<_>>();
    keys.extend(filtered_keys);
    keys.extend(skipped.keys().cloned());
    Exclusions {
        keys,
        skipped: skipped
            .into_iter()
            .map(|(key, reason)| SkippedEntry { key, reason })
            .collect(),
    }
}

fn local_skips(entries: &[ExcludedEntry]) -> BTreeMap<EntryKey, SkipReason> {
    let mut skipped = BTreeMap::new();
    for entry in entries {
        let reason = match entry.reason {
            ExcludeReason::Filtered(_) | ExcludeReason::EngineTemporary => continue,
            ExcludeReason::Symlink => SkipReason::Symlink,
            ExcludeReason::UnreadableDir => SkipReason::Unreadable,
        };
        skipped.entry(entry.key.clone()).or_insert(reason);
    }
    skipped
}

fn collect_filtered_keys(input: ExclusionInput<'_>, filtered_keys: &mut BTreeSet<EntryKey>) {
    let mut files_by_parent = BTreeMap::<&str, Vec<&str>>::new();
    for entry in [input.local, input.base, input.remote]
        .into_iter()
        .flatten()
        .filter(|entry| !entry.is_dir && !is_engine_temporary_name(&entry.name))
    {
        files_by_parent
            .entry(&entry.parent_dir)
            .or_default()
            .push(&entry.name);
    }
    for files in files_by_parent.values_mut() {
        files.sort_unstable();
        files.dedup();
    }
    let mut evaluated_dirs = BTreeSet::<(&str, &str)>::new();
    for entry in input
        .base
        .iter()
        .chain(input.remote)
        .chain(input.local.iter().filter(|entry| entry.is_dir))
    {
        if is_engine_temporary_name(&entry.name) {
            filtered_keys.insert(entry.key());
            continue;
        }
        if entry.is_dir && !evaluated_dirs.insert((&entry.parent_dir, &entry.name)) {
            continue;
        }
        let marker_files: &[&str] = if entry.is_dir {
            let path = join_rel_path(&entry.parent_dir, &entry.name);
            files_by_parent
                .get(path.as_str())
                .map_or(&[], Vec::as_slice)
        } else {
            &[]
        };
        let decision = input.filter.evaluate(&FilterContext {
            vault_id: input.vault_id,
            parent_dir: &entry.parent_dir,
            name: &entry.name,
            is_dir: entry.is_dir,
            marker_files,
        });
        if matches!(decision, FilterDecision::Ignore(_)) {
            filtered_keys.insert(entry.key());
        }
    }
    // Evaluate virtual ancestor directories so manifests that omit folder entries still filter
    // excluded subtrees before InvalidName/CaseCollision checks.
    for entry in input.base.iter().chain(input.remote) {
        for (parent, name) in ancestors(&entry.parent_dir) {
            if !evaluated_dirs.insert((parent, name)) {
                continue;
            }
            if is_engine_temporary_name(name) {
                filtered_keys.insert(EntryKey::new(parent, name));
                continue;
            }
            let path = join_rel_path(parent, name);
            let marker_files: &[&str] = files_by_parent
                .get(path.as_str())
                .map_or(&[], Vec::as_slice);
            let decision = input.filter.evaluate(&FilterContext {
                vault_id: input.vault_id,
                parent_dir: parent,
                name,
                is_dir: true,
                marker_files,
            });
            if matches!(decision, FilterDecision::Ignore(_)) {
                filtered_keys.insert(EntryKey::new(parent, name));
            }
        }
    }
}

fn collect_invalid_names(
    remote: &[NodeSnapshot],
    rules: NameRules,
    filtered_keys: &BTreeSet<EntryKey>,
    skipped: &mut BTreeMap<EntryKey, SkipReason>,
) {
    let filtered = borrowed_keys(filtered_keys);
    for entry in remote {
        if contains_snapshot_or_ancestor(&filtered, entry) {
            continue;
        }
        let key = (entry.parent_dir.as_str(), entry.name.as_str());
        for (parent, name) in std::iter::once(key).chain(ancestors(&entry.parent_dir)) {
            if is_engine_temporary_name(name) {
                continue;
            }
            if let Err(problem) = check_name(name, rules) {
                skipped
                    .entry(EntryKey::new(parent, name))
                    .or_insert(SkipReason::InvalidName(problem));
            }
        }
    }
}

fn collect_case_collisions(
    remote: &[NodeSnapshot],
    filtered_keys: &BTreeSet<EntryKey>,
    skipped: &mut BTreeMap<EntryKey, SkipReason>,
) {
    let filtered = borrowed_keys(filtered_keys);
    let mut names_by_case = BTreeMap::new();
    for entry in remote {
        if contains_snapshot_or_ancestor(&filtered, entry) {
            continue;
        }
        let parent = entry.parent_dir.as_str();
        let name = entry.name.as_str();
        if is_engine_temporary_name(name) {
            continue;
        }
        let first_name = names_by_case
            .entry((parent, name.to_lowercase()))
            .or_insert(name);
        if *first_name != name {
            skipped
                .entry(EntryKey::new(parent, *first_name))
                .or_insert(SkipReason::CaseCollision);
            skipped
                .entry(entry.key())
                .or_insert(SkipReason::CaseCollision);
        }
    }
}
