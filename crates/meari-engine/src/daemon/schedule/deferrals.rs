use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use meari_core::model::EntryKey;

use super::{SchedulerConfig, deadline, doubled};

#[derive(Debug, Default)]
pub(super) struct Deferrals {
    keys: BTreeMap<EntryKey, Deferral>,
}

impl Deferrals {
    pub(super) fn next_expiry(&self) -> Option<Instant> {
        self.keys
            .values()
            .filter_map(|entry| entry.expires_at)
            .min()
    }

    pub(super) fn expire(&mut self, now: Instant) -> bool {
        let mut expired = false;
        for entry in self.keys.values_mut() {
            if entry.expires_at.is_some_and(|at| at <= now) {
                entry.expires_at = None;
                expired = true;
            }
        }
        expired
    }

    pub(super) fn active_keys(&self) -> BTreeSet<EntryKey> {
        self.keys
            .iter()
            .filter(|(_, entry)| entry.expires_at.is_some())
            .map(|(key, _)| key.clone())
            .collect()
    }

    pub(super) fn local_change(&mut self, now: Instant, key: &EntryKey, quiet: Duration) -> bool {
        let path = key.to_rel_path();
        let quiet_at = deadline(now, quiet);
        let mut deferred = false;
        for (key, entry) in &mut self.keys {
            if let Some(expires_at) = &mut entry.expires_at
                && matches_path(&path, &key.to_rel_path())
            {
                *expires_at = (*expires_at).max(quiet_at);
                deferred = true;
            }
        }
        deferred
    }

    pub(super) fn clear_inactive(&mut self) {
        self.keys.retain(|_, entry| entry.expires_at.is_some());
    }

    /// Events before the deferral are no later than `now`, and the delay is never shorter than
    /// the quiet time with the default timings, so only later events (`local_change`) can push
    /// the end back.
    pub(super) fn defer(&mut self, now: Instant, key: EntryKey, config: &SchedulerConfig) {
        let delay = self
            .keys
            .get(&key)
            .map_or(config.deferral_initial, |entry| {
                doubled(entry.delay, config.deferral_max)
            });
        self.keys.insert(
            key,
            Deferral {
                delay,
                expires_at: Some(deadline(now, delay)),
            },
        );
    }
}

#[derive(Debug)]
struct Deferral {
    delay: Duration,
    // Keep the delay after expiry until a round completes with the key eligible.
    expires_at: Option<Instant>,
}

fn matches_path(path: &str, parent: &str) -> bool {
    path == parent
        || path
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
}
