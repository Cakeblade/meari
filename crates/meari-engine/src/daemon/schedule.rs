//! The per-vault scheduler (`docs/modules/daemon/interface.md` §6). A pure state machine: every
//! input carries the current time, and it never reads a clock.

mod deferrals;
mod finish;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use meari_core::model::EntryKey;
use meari_core::storage::ETag;

use deferrals::Deferrals;

/// Timings of the defaults table in interface §6.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchedulerConfig {
    /// Run once local changes have been quiet this long...
    pub debounce_quiet: Duration,
    /// ...but no later than this after the first change.
    pub debounce_max: Duration,
    /// Interval after a successful manifest poll.
    pub poll_interval: Duration,
    /// Failed polls double the interval up to this.
    pub poll_backoff_max: Duration,
    /// Safety scan interval while file watching is active.
    pub safety_scan: Duration,
    /// Safety scan interval while file watching is not set up.
    pub safety_scan_unwatched: Duration,
    /// First delay after a round skipped keys for reasons that may clear soon.
    pub retry_soon_initial: Duration,
    /// Maximum delay between early retries.
    pub retry_soon_max: Duration,
    /// First delay after a transient error.
    pub transient_initial: Duration,
    /// Maximum delay after a transient error.
    pub transient_max: Duration,
    /// Fixed delay while another process holds the vault lock.
    pub lock_busy_retry: Duration,
    /// Delay after a vault configuration error.
    pub vault_config_retry: Duration,
    /// Least time between two judgment rounds while held.
    pub hold_replan_min: Duration,
    /// Delay the first time a changing key is deferred.
    pub deferral_initial: Duration,
    /// Maximum delay from repeated deferrals, before accounting for recent events.
    pub deferral_max: Duration,
    /// A deferred key stays deferred until its path has been quiet this long.
    pub deferral_quiet: Duration,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            debounce_quiet: Duration::from_secs(2),
            debounce_max: Duration::from_secs(30),
            poll_interval: Duration::from_secs(15),
            poll_backoff_max: Duration::from_secs(300),
            safety_scan: Duration::from_mins(15),
            safety_scan_unwatched: Duration::from_secs(60),
            retry_soon_initial: Duration::from_secs(30),
            retry_soon_max: Duration::from_secs(300),
            transient_initial: Duration::from_secs(5),
            transient_max: Duration::from_secs(300),
            lock_busy_retry: Duration::from_secs(5),
            vault_config_retry: Duration::from_mins(10),
            hold_replan_min: Duration::from_secs(30),
            deferral_initial: Duration::from_secs(30),
            deferral_max: Duration::from_secs(300),
            deferral_quiet: Duration::from_secs(30),
        }
    }
}

/// Why a round runs; several can apply at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Trigger {
    /// Initial scan of the vault.
    Startup,
    /// A local change was reported.
    LocalChange,
    /// A poll detected a different manifest.
    RemoteChange,
    /// A new approval token arrived.
    Approval,
    /// Another process resolved the hold.
    HoldReleased,
    /// Exclusion rules or the default filter changed.
    ExclusionsChanged,
    /// An excluded key is ready to be tried again.
    DeferralExpired,
    /// The periodic full scan is due.
    SafetyScan,
    /// A retry deadline is due.
    Retry,
}

/// A round the runtime should run now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoundRequest {
    /// The pending approval token, if any.
    pub accept_token: Option<String>,
    /// Keys to leave out of this round.
    pub deferred: BTreeSet<EntryKey>,
    /// Reasons carried by this round.
    pub triggers: BTreeSet<Trigger>,
}

/// What the runtime should do next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Start a round immediately.
    Run(RoundRequest),
    /// `HEAD` the manifest and report with `poll_finished`.
    Poll,
    /// Nothing is due before this time (unless a new input arrives).
    Wait(Instant),
}

/// What a manifest `HEAD` found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PollResult {
    /// The manifest exists with this tag.
    Found(ETag),
    /// The manifest was absent.
    Missing,
    /// The manifest could not be checked.
    Failed,
}

/// Scheduling state of one vault.
#[derive(Debug)]
pub struct VaultScheduler {
    config: SchedulerConfig,
    marked: BTreeSet<Trigger>,
    local_changes: Option<LocalChanges>,
    running: bool,
    accept_token: Option<String>,
    /// End of the last judgment round while held; `None` when not held.
    judged_at: Option<Instant>,
    seen_manifest: SeenManifest,
    poll_requested: bool,
    poll_at: Instant,
    poll_interval: Duration,
    safety_at: Instant,
    safety_interval: Duration,
    safety_base: Instant,
    error_retry_at: Option<Instant>,
    transient_interval: Duration,
    retry_at: Option<Instant>,
    retry_soon_interval: Duration,
    deferrals: Deferrals,
}

impl VaultScheduler {
    /// A new scheduler whose first round (`Trigger::Startup`) is due at once.
    pub fn new(config: SchedulerConfig, now: Instant) -> Self {
        Self {
            marked: BTreeSet::from([Trigger::Startup]),
            local_changes: None,
            running: false,
            accept_token: None,
            judged_at: None,
            seen_manifest: SeenManifest::Unseen,
            poll_requested: false,
            poll_at: deadline(now, config.poll_interval),
            poll_interval: config.poll_interval,
            safety_at: deadline(now, config.safety_scan),
            safety_interval: config.safety_scan,
            safety_base: now,
            error_retry_at: None,
            transient_interval: config.transient_initial,
            retry_at: None,
            retry_soon_interval: config.retry_soon_initial,
            deferrals: Deferrals::default(),
            config,
        }
    }

    /// The next thing to do. Returning `Run` consumes the triggers of that round; the runtime
    /// reports its end with `round_finished` before asking again.
    pub fn next_action(&mut self, now: Instant) -> Action {
        let round_at = if self.running {
            None
        } else {
            Some(self.round_due_at(now))
        };
        if round_at.is_some_and(|at| at <= now) {
            self.poll_requested = false;
            return Action::Run(self.start_round(now));
        }
        if self.poll_requested || self.poll_at <= now {
            return Action::Poll;
        }
        Action::Wait(round_at.map_or(self.poll_at, |at| at.min(self.poll_at)))
    }

    fn round_due_at(&self, now: Instant) -> Instant {
        if [
            Trigger::Startup,
            Trigger::Approval,
            Trigger::HoldReleased,
            Trigger::ExclusionsChanged,
        ]
        .iter()
        .any(|trigger| self.marked.contains(trigger))
        {
            return now;
        }
        let held = self.judged_at.is_some() && self.accept_token.is_none();
        let local_at = self.local_changes.as_ref().map(|changes| {
            let quiet = deadline(changes.last, self.config.debounce_quiet);
            if held {
                quiet
            } else {
                quiet.min(deadline(changes.first, self.config.debounce_max))
            }
        });
        let earliest = [
            local_at,
            self.marked.contains(&Trigger::RemoteChange).then_some(now),
            self.deferrals.next_expiry(),
            self.error_retry_at,
            self.retry_at,
        ]
        .into_iter()
        .flatten()
        .fold(self.safety_at, Instant::min);

        let after_error = self.error_retry_at.map_or(earliest, |at| at.max(earliest));
        if let Some(judged_at) = self.judged_at
            && self.accept_token.is_none()
        {
            return after_error.max(deadline(judged_at, self.config.hold_replan_min));
        }
        after_error
    }

    fn start_round(&mut self, now: Instant) -> RoundRequest {
        let mut triggers = std::mem::take(&mut self.marked);
        if self.local_changes.take().is_some() {
            triggers.insert(Trigger::LocalChange);
        }
        if self.safety_at <= now {
            triggers.insert(Trigger::SafetyScan);
        }
        let error_retry = self.error_retry_at.take();
        let retry = self.retry_at.take();
        if [error_retry, retry]
            .into_iter()
            .flatten()
            .any(|at| at <= now)
        {
            triggers.insert(Trigger::Retry);
        }
        if self.deferrals.expire(now) {
            triggers.insert(Trigger::DeferralExpired);
        }
        self.running = true;
        RoundRequest {
            accept_token: self.accept_token.clone(),
            deferred: self.deferrals.active_keys(),
            triggers,
        }
    }

    /// A local change; `None` when the path is unknown (event overflow, watch errors).
    pub fn local_change(&mut self, now: Instant, key: Option<EntryKey>) {
        if let Some(key) = key
            && self
                .deferrals
                .local_change(now, &key, self.config.deferral_quiet)
        {
            return;
        }
        let changes = self.local_changes.get_or_insert(LocalChanges {
            first: now,
            last: now,
        });
        changes.last = now;
    }

    /// Update the poll deadline and mark any manifest change.
    pub fn poll_finished(&mut self, now: Instant, result: PollResult) {
        self.poll_requested = false;
        self.poll_interval = match result {
            PollResult::Found(..) | PollResult::Missing => self.config.poll_interval,
            PollResult::Failed => doubled(self.poll_interval, self.config.poll_backoff_max),
        };
        self.poll_at = deadline(now, self.poll_interval);
        if let SeenManifest::Seen(etag) = &self.seen_manifest {
            let changed = match result {
                PollResult::Found(found) => etag.as_ref() != Some(&found),
                PollResult::Missing => etag.is_some(),
                PollResult::Failed => false,
            };
            if changed {
                self.marked.insert(Trigger::RemoteChange);
            }
        }
    }

    /// An approval request found in the mailbox (sent again every time it is still pending).
    pub fn approval_requested(&mut self, _now: Instant, token: String) {
        if self.accept_token.as_deref() != Some(token.as_str()) {
            self.accept_token = Some(token);
            self.marked.insert(Trigger::Approval);
        }
    }

    /// The open hold issue disappeared from the database (released by the CLI).
    pub fn hold_released(&mut self, _now: Instant) {
        self.judged_at = None;
        self.drop_approval();
        self.marked.insert(Trigger::HoldReleased);
    }

    /// Exclusion rules or the default filter changed; replan at once.
    pub fn exclusions_changed(&mut self, _now: Instant) {
        self.marked.insert(Trigger::ExclusionsChanged);
    }

    /// Forgets the pending approval, including an `Approval` trigger that has not run yet (it
    /// may have arrived while a round was running).
    fn drop_approval(&mut self) {
        self.accept_token = None;
        self.marked.remove(&Trigger::Approval);
    }

    /// Set the safety scan interval using the existing scan time base.
    pub fn set_watching(&mut self, _now: Instant, watching: bool) {
        self.safety_interval = if watching {
            self.config.safety_scan
        } else {
            self.config.safety_scan_unwatched
        };
        self.safety_at = deadline(self.safety_base, self.safety_interval);
    }

    /// The machine woke from sleep.
    pub fn resumed(&mut self, now: Instant) {
        self.poll_at = now;
        if let Some(at) = &mut self.error_retry_at {
            *at = now;
        }
        if let Some(at) = &mut self.retry_at {
            *at = now;
        }
        self.transient_interval = self.config.transient_initial;
        self.poll_interval = self.config.poll_interval;
        self.retry_soon_interval = self.config.retry_soon_initial;
    }

    /// Request an immediate manifest poll after an external change, preserving backoff.
    pub fn poll_now(&mut self, _now: Instant) {
        self.poll_requested = true;
    }

    /// Whether the last judgment left an unresolved hold.
    pub fn is_held(&self) -> bool {
        self.judged_at.is_some()
    }
}

#[derive(Debug)]
struct LocalChanges {
    first: Instant,
    last: Instant,
}

#[derive(Debug)]
enum SeenManifest {
    Unseen,
    Seen(Option<ETag>),
}

fn deadline(now: Instant, delay: Duration) -> Instant {
    if let Some(at) = now.checked_add(delay) {
        return at;
    }

    // Instant has a platform-dependent upper bound.
    let mut lower = Duration::ZERO;
    let mut upper = delay;
    let mut reachable = now;
    loop {
        let remaining = upper.saturating_sub(lower);
        if remaining <= Duration::from_nanos(1) {
            return reachable;
        }
        let middle = lower.saturating_add(remaining / 2);
        if let Some(at) = now.checked_add(middle) {
            lower = middle;
            reachable = at;
        } else {
            upper = middle;
        }
    }
}

fn doubled(interval: Duration, max: Duration) -> Duration {
    interval.saturating_mul(2).min(max)
}
