use std::time::Duration;

use crate::gc::{GcBlock, GcError, GcOutcome, GcReport, GcSkip, GcStop};

/// Bucket GC timings (daemon interface §8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GcSchedule {
    /// Age after which trash entries are eligible for deletion.
    pub retention: Duration,
    /// Minimum age before unreferenced blobs are swept.
    pub grace: Duration,
    /// Target cooldown interval between completed GC runs.
    pub interval: Duration,
    /// Delay after daemon startup before the first scheduled GC check.
    pub first_delay: Duration,
    /// Delay before retrying after a transient failure or interrupted run.
    pub retry_delay: Duration,
    /// Delay before rechecking when another daemon holds the GC lease.
    pub lease_wait: Duration,
    /// Delay before retrying when a forced or approved run is requested.
    pub approval_retry: Duration,
}

impl Default for GcSchedule {
    fn default() -> Self {
        Self {
            retention: Duration::from_hours(30 * 24),
            grace: Duration::from_hours(7 * 24),
            interval: Duration::from_hours(24),
            first_delay: Duration::from_mins(5),
            retry_delay: Duration::from_hours(1),
            lease_wait: Duration::from_hours(1),
            approval_retry: Duration::from_mins(1),
        }
    }
}

/// Delay before the next scheduled attempt after a scheduled or forced run.
pub fn next_gc_delay(result: &Result<GcReport, GcError>, schedule: &GcSchedule) -> Duration {
    let Ok(report) = result else {
        return schedule.retry_delay;
    };
    match &report.outcome {
        GcOutcome::Completed | GcOutcome::Skipped(GcSkip::UnknownLease) => schedule.interval,
        GcOutcome::DeletionBlocked(blocks) => {
            let transient = blocks.iter().any(|block| match block {
                GcBlock::UnreadableManifest { transient, .. } => *transient,
                GcBlock::UnknownKey(_key) => false,
            });
            if transient {
                schedule.retry_delay
            } else {
                schedule.interval
            }
        }
        GcOutcome::Skipped(GcSkip::Cooldown {
            last_completed_at_ms,
        }) => cooldown_delay(
            *last_completed_at_ms,
            report.remote_now_ms,
            schedule.interval,
        ),
        GcOutcome::Skipped(GcSkip::LeaseHeld { .. } | GcSkip::LeaseContended) => {
            schedule.lease_wait
        }
        GcOutcome::Stopped(
            GcStop::LeaseLost
            | GcStop::LeaseExpiring
            | GcStop::ClockJump
            | GcStop::BatchTooSlow
            | GcStop::Cancelled,
        ) => schedule.retry_delay,
    }
}

fn cooldown_delay(
    last_completed_at_ms: i64,
    remote_now_ms: Option<i64>,
    interval: Duration,
) -> Duration {
    let Some(now) = remote_now_ms else {
        return interval;
    };
    let remaining_ms = last_completed_at_ms
        .saturating_add(duration_ms(interval))
        .saturating_sub(now);
    let remaining = Duration::from_millis(u64::try_from(remaining_ms).unwrap_or(0));
    remaining.clamp(Duration::from_secs(60).min(interval), interval)
}

pub(super) fn duration_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}
