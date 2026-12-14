use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use meari_core::index::{InboxIssue, IndexError};
use tokio::sync::watch;
use tokio::task::spawn_blocking;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::record::index_task_error;
use super::{DaemonContext, resume_changed, sleep_until};
use crate::daemon::gc_schedule::{GcSchedule, duration_ms, next_gc_delay};
use crate::gc::{
    Collector, EmptyTrashOutcome, GcClock, GcControl, GcMode, GcOptions, GcOutcome, GcSkip,
    GcTrigger,
};
use crate::sync::EngineError;

/// Runs scheduled bucket GC and acts on trash approvals until shutdown (interface §6).
pub async fn run_gc_loop(
    context: Arc<DaemonContext>,
    schedule: GcSchedule,
    clock: Arc<dyn GcClock>,
    shutdown: CancellationToken,
    resumed: watch::Receiver<u64>,
) {
    let mut options = GcOptions::new(&context.device_name);
    options.retention_ms = duration_ms(schedule.retention);
    options.grace_ms = duration_ms(schedule.grace);
    options.cooldown_ms = duration_ms(schedule.interval);
    let control = GcControl {
        cancel: shutdown,
        clock,
    };
    GcLoop {
        context: &context,
        schedule,
        collector: context.engine.collector(),
        options,
        control,
        warned_issues: HashSet::new(),
    }
    .run(resumed)
    .await;
}

struct GcLoop<'a> {
    context: &'a DaemonContext,
    schedule: GcSchedule,
    collector: Collector,
    options: GcOptions,
    control: GcControl,
    warned_issues: HashSet<i64>,
}

enum Wake {
    Shutdown,
    Resumed,
    Mailbox,
    Scheduled,
}

impl GcLoop<'_> {
    async fn run(mut self, resumed: watch::Receiver<u64>) {
        let mut resumed = Some(resumed);
        let mut next_run =
            GcDeadline::after(self.schedule.first_delay, self.control.clock.as_ref());
        let mut mailbox_at = Some(Instant::now());
        loop {
            let wake = tokio::select! {
                biased;
                () = self.control.cancel.cancelled() => Wake::Shutdown,
                () = resume_changed(&mut resumed) => Wake::Resumed,
                () = sleep_until(mailbox_at) => Wake::Mailbox,
                () = sleep_until(next_run.monotonic) => Wake::Scheduled,
            };
            match wake {
                Wake::Shutdown => return,
                Wake::Resumed => next_run.resume(self.control.clock.as_ref()),
                Wake::Mailbox => {
                    let Some(batch) = self.read_mailbox().await else {
                        return;
                    };
                    let delay = if batch.failed {
                        self.schedule.approval_retry
                    } else {
                        self.context.config.mailbox_interval
                    };
                    mailbox_at = Instant::now().checked_add(delay);
                    if batch.emptied && !self.control.cancel.is_cancelled() {
                        next_run = self.run_round(GcTrigger::Forced).await;
                    }
                }
                Wake::Scheduled => {
                    next_run = self.run_round(GcTrigger::Scheduled).await;
                }
            }
        }
    }

    async fn run_round(&self, trigger: GcTrigger) -> GcDeadline {
        let result = self
            .collector
            .run_gc(&self.options, trigger, GcMode::Run, &self.control)
            .await;
        if let Err(error) = &result {
            tracing::warn!(%error, "GC run failed");
        } else if let Ok(report) = &result
            && report.outcome == GcOutcome::Skipped(GcSkip::UnknownLease)
        {
            tracing::warn!("GC run skipped an unknown lease");
        }
        GcDeadline::after(
            next_gc_delay(&result, &self.schedule),
            self.control.clock.as_ref(),
        )
    }

    async fn read_mailbox(&mut self) -> Option<ApprovalBatch> {
        let mut batch = ApprovalBatch::default();
        let approvals = match pending_approvals(self.context).await {
            Ok(approvals) => approvals,
            Err(error) => {
                tracing::warn!(%error, "could not read GC approvals");
                return Some(batch);
            }
        };
        for issue in approvals {
            if self.control.cancel.is_cancelled() {
                return None;
            }
            let InboxIssue {
                issue_id, vault_id, ..
            } = issue;
            if let Err(error) = check_approval_remote(self.context, &vault_id).await {
                if matches!(
                    error,
                    EngineError::VaultNotFound(..)
                        | EngineError::Index(IndexError::VaultNotFound(..))
                ) {
                    tracing::debug!(issue_id, vault_id, %error, "skipping GC approval");
                } else if self.warned_issues.insert(issue_id) {
                    tracing::warn!(issue_id, vault_id, %error, "skipping GC approval");
                }
                continue;
            }
            match self
                .collector
                .empty_trash(&self.context.device_name, &vault_id, &self.control)
                .await
            {
                Ok(EmptyTrashOutcome::Emptied { removed }) => {
                    batch.emptied = true;
                    if let Err(error) = complete_approval(self.context, issue_id).await {
                        batch.failed = true;
                        tracing::warn!(issue_id, vault_id, %error, "could not complete GC approval");
                    }
                    self.context.poll_requests.request(&vault_id);
                    tracing::info!(vault_id, removed, "emptied trash");
                }
                Ok(EmptyTrashOutcome::Cancelled) => return None,
                Err(error) => {
                    batch.failed = true;
                    tracing::warn!(issue_id, vault_id, %error, "could not empty trash");
                }
            }
        }
        Some(batch)
    }
}

#[derive(Default)]
struct ApprovalBatch {
    emptied: bool,
    failed: bool,
}

async fn pending_approvals(context: &DaemonContext) -> Result<Vec<InboxIssue>, IndexError> {
    let inbox = Arc::clone(&context.inbox);
    spawn_blocking(move || inbox.pending_gc_approvals())
        .await
        .map_err(|error| index_task_error(&error))?
}

async fn check_approval_remote(context: &DaemonContext, vault_id: &str) -> Result<(), EngineError> {
    let index = Arc::clone(&context.engine.index);
    let id = vault_id.to_owned();
    let vault = spawn_blocking(move || index.get_vault(&id))
        .await
        .map_err(|error| index_task_error(&error))??
        .ok_or_else(|| EngineError::VaultNotFound(vault_id.to_owned()))?;
    if vault.remote != context.remote {
        return Err(EngineError::RemoteMismatch {
            registered: vault.remote,
            configured: context.remote.clone(),
        });
    }
    Ok(())
}

async fn complete_approval(context: &DaemonContext, issue_id: i64) -> Result<(), IndexError> {
    let inbox = Arc::clone(&context.inbox);
    let result = spawn_blocking(move || inbox.complete_gc_approval(issue_id))
        .await
        .map_err(|error| index_task_error(&error))?;
    match result {
        Ok(()) | Err(IndexError::IssueNotFound(..)) => Ok(()),
        Err(error) => Err(error),
    }
}

struct GcDeadline {
    monotonic: Option<Instant>,
    wall_ms: i64,
}

impl GcDeadline {
    fn after(delay: Duration, clock: &dyn GcClock) -> Self {
        Self {
            monotonic: Instant::now().checked_add(delay),
            wall_ms: clock.wall_ms().saturating_add(duration_ms(delay)),
        }
    }

    fn resume(&mut self, clock: &dyn GcClock) {
        let remaining_ms = self.wall_ms.saturating_sub(clock.wall_ms());
        let remaining = Duration::from_millis(u64::try_from(remaining_ms).unwrap_or(0));
        self.monotonic = Instant::now().checked_add(remaining);
    }
}
