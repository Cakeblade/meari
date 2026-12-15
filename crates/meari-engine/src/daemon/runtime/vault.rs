use std::future::pending;
use std::io;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Instant;

use meari_core::index::{IndexError, RoundRecord, VaultRecord};
use meari_core::model::manifest_object_key;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch};
use tokio::time::{self, Instant as TokioInstant};
use tokio_util::sync::CancellationToken;

use super::record::{RoundWrite, index_task_error, read_mailbox, wall_time_ms};
use super::watching::VaultWatch;
use super::{DaemonContext, VaultExit, now, resume_changed, sleep_until};
use crate::daemon::outcome::{ErrorClass, RoundOutcome, round_outcome, round_record};
use crate::daemon::schedule::{Action, PollResult, RoundRequest, Trigger, VaultScheduler};
use crate::lock::{LockError, LockGuard, lock_vault};
use crate::round::SkippedEntry;
use crate::sync::{EngineError, RoundControl, SyncOptions, SyncOutcome, SyncReport};

pub(super) struct VaultLoop<'a> {
    context: &'a DaemonContext,
    vault: &'a VaultRecord,
    shutdown: &'a CancellationToken,
    resumed: Option<watch::Receiver<u64>>,
    sync_requests: Option<broadcast::Receiver<String>>,
    poll_requests: Option<broadcast::Receiver<String>>,
    scheduler: VaultScheduler,
    watcher: VaultWatch,
    previous_skips: Vec<SkippedEntry>,
    poll_failing: bool,
}

enum Wake {
    Shutdown,
    Signal,
    Deadline,
}

impl<'a> VaultLoop<'a> {
    pub(super) fn new(
        context: &'a DaemonContext,
        vault: &'a VaultRecord,
        shutdown: &'a CancellationToken,
        resumed: watch::Receiver<u64>,
    ) -> Self {
        Self {
            context,
            vault,
            shutdown,
            resumed: Some(resumed),
            sync_requests: Some(context.sync_requests.subscribe()),
            poll_requests: Some(context.poll_requests.subscribe()),
            scheduler: VaultScheduler::new(context.config.schedule.clone(), now()),
            watcher: VaultWatch::default(),
            previous_skips: Vec::new(),
            poll_failing: false,
        }
    }

    pub(super) async fn run(mut self) -> VaultExit {
        let mut mailbox_at = Some(now());
        while !self.shutdown.is_cancelled() {
            if mailbox_at.is_some_and(|at| at <= now()) {
                read_mailbox(self.context, &self.vault.vault_id, &mut self.scheduler).await;
                mailbox_at = now().checked_add(self.context.config.mailbox_interval);
                if self.shutdown.is_cancelled() {
                    return VaultExit::Shutdown;
                }
            }

            match self.scheduler.next_action(now()) {
                Action::Run(request) => {
                    if let ControlFlow::Break(exit) = self.run_round(request).await {
                        return exit;
                    }
                }
                Action::Poll => self.poll_manifest().await,
                Action::Wait(at) => {
                    let at = mailbox_at.map_or(at, |mailbox| at.min(mailbox));
                    if matches!(self.wait_until(Some(at)).await, Wake::Shutdown) {
                        return VaultExit::Shutdown;
                    }
                }
            }
        }
        VaultExit::Shutdown
    }

    async fn run_round(&mut self, request: RoundRequest) -> ControlFlow<VaultExit> {
        let vault_id = &self.vault.vault_id;
        refresh_filter_cache(self.context, vault_id).await;
        if self.shutdown.is_cancelled() {
            return ControlFlow::Break(VaultExit::Shutdown);
        }
        if self.watcher.needs_restart() || request.triggers.contains(&Trigger::SafetyScan) {
            self.watcher
                .restart(self.context, self.vault, &mut self.scheduler)
                .await;
        }
        if self.shutdown.is_cancelled() {
            return ControlFlow::Break(VaultExit::Shutdown);
        }

        let lock = match take_lock(self.context, vault_id).await {
            Ok(lock) => lock,
            Err(LockError::Busy) => {
                tracing::debug!(vault_id, "vault lock is busy");
                self.scheduler.round_finished(now(), RoundOutcome::LockBusy);
                return ControlFlow::Continue(());
            }
            Err(error @ LockError::Io(..)) => {
                tracing::info!(vault_id, %error, "sync round failed");
                let record = RoundRecord::Failed {
                    message: error.to_string(),
                };
                return self
                    .finish_round(
                        RoundOutcome::Failed(ErrorClass::Transient),
                        Some(record),
                        None,
                    )
                    .await;
            }
        };
        let result = self.sync_round(request).await;
        if matches!(result, Err(EngineError::RootMissing(..))) {
            self.watcher.mark_for_restart();
        }
        let outcome = round_outcome(&result);
        let record = round_record(
            &result,
            wall_time_ms(),
            Some(&self.context.config.trash_limits),
        );
        self.log_round(result);
        self.finish_round(outcome, record, Some(lock)).await
    }

    async fn sync_round(&mut self, request: RoundRequest) -> Result<SyncReport, EngineError> {
        let options = SyncOptions {
            device_name: self.context.device_name.clone(),
            remote: self.context.remote.clone(),
            safety_limits: self.context.safety_limits,
            accept_token: request.accept_token,
        };
        let control = RoundControl {
            cancel: self.shutdown.clone(),
            deferred: request.deferred,
            transfers: self.context.transfers.clone(),
        };
        let round = self
            .context
            .engine
            .sync_once_with(&self.vault.vault_id, &options, &control);
        tokio::pin!(round);
        loop {
            tokio::select! {
                biased;
                () = self.watcher.changed(&mut self.scheduler) => {}
                () = resume_changed(&mut self.resumed) => self.scheduler.resumed(now()),
                () = vault_requested(&mut self.sync_requests, &self.vault.vault_id) => {
                    self.scheduler.exclusions_changed(now());
                }
                () = vault_requested(&mut self.poll_requests, &self.vault.vault_id) => {
                    self.scheduler.poll_now(now());
                }
                result = &mut round => return result,
            }
        }
    }

    async fn finish_round(
        &mut self,
        outcome: RoundOutcome,
        record: Option<RoundRecord>,
        lock: Option<LockGuard>,
    ) -> ControlFlow<VaultExit> {
        if matches!(outcome, RoundOutcome::Failed(ErrorClass::VaultRemoved)) {
            return ControlFlow::Break(VaultExit::Removed);
        }
        let Some(record) = record else {
            self.scheduler.round_finished(now(), outcome);
            return ControlFlow::Continue(());
        };
        let write = Arc::new(RoundWrite::new(&self.vault.vault_id, record, lock));
        while let Err(error) = write.write(&self.context.engine.index).await {
            if matches!(error, IndexError::VaultNotFound(..)) {
                return ControlFlow::Break(VaultExit::Removed);
            }
            tracing::error!(
                vault_id = self.vault.vault_id,
                %error,
                "could not write round record"
            );
            let retry_at = now().checked_add(self.context.config.mailbox_interval);
            if !self.wait_for_retry(retry_at).await {
                tracing::error!(
                    vault_id = self.vault.vault_id,
                    "discarding unwritten round record when the vault loop stopped"
                );
                return ControlFlow::Break(VaultExit::Shutdown);
            }
        }
        self.scheduler.round_finished(now(), outcome);
        ControlFlow::Continue(())
    }

    async fn wait_for_retry(&mut self, retry_at: Option<Instant>) -> bool {
        loop {
            match self.wait_until(retry_at).await {
                Wake::Deadline => return true,
                Wake::Shutdown => return false,
                Wake::Signal => {}
            }
        }
    }

    async fn poll_manifest(&mut self) {
        let key = manifest_object_key(&self.vault.vault_id);
        let timeout = self.context.config.poll_timeout;
        let poll = time::timeout(timeout, self.context.engine.store.head(&key));
        let result = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return,
            result = poll => result,
        };
        let (result, failure) = match result {
            Ok(Ok(Some(meta))) => (PollResult::Found(meta.etag), None),
            Ok(Ok(None)) => (PollResult::Missing, None),
            Ok(Err(error)) => (PollResult::Failed, Some(error.to_string())),
            Err(..) => (
                PollResult::Failed,
                Some(format!("no answer within {} s", timeout.as_secs())),
            ),
        };
        self.log_poll(failure.as_deref());
        self.scheduler.poll_finished(now(), result);
    }

    /// Logs only the changes, so an outage of any length leaves two lines at the default level.
    fn log_poll(&mut self, failure: Option<&str>) {
        let vault_id = &self.vault.vault_id;
        match (failure, self.poll_failing) {
            (Some(error), false) => {
                tracing::warn!(
                    vault_id,
                    error,
                    "manifest poll failed; retrying with backoff"
                );
            }
            (Some(error), true) => tracing::debug!(vault_id, error, "manifest poll failed again"),
            (None, true) => tracing::info!(vault_id, "manifest poll recovered"),
            (None, false) => {}
        }
        self.poll_failing = failure.is_some();
    }

    async fn wait_until(&mut self, at: Option<Instant>) -> Wake {
        tokio::select! {
            biased;
            () = self.shutdown.cancelled() => Wake::Shutdown,
            () = self.watcher.changed(&mut self.scheduler) => Wake::Signal,
            () = resume_changed(&mut self.resumed) => {
                self.scheduler.resumed(now());
                Wake::Signal
            }
            () = vault_requested(&mut self.sync_requests, &self.vault.vault_id) => {
                self.scheduler.exclusions_changed(now());
                Wake::Signal
            }
            () = vault_requested(&mut self.poll_requests, &self.vault.vault_id) => {
                self.scheduler.poll_now(now());
                Wake::Signal
            }
            () = sleep_until(at.map(TokioInstant::from_std)) => Wake::Deadline,
        }
    }

    fn log_round(&mut self, result: Result<SyncReport, EngineError>) {
        let vault_id = &self.vault.vault_id;
        let skipped = match result {
            Ok(report) => {
                // The engine already logs completion, counts, approval, and completed-round skips.
                if matches!(report.outcome, SyncOutcome::NeedsApproval { .. }) {
                    for entry in &report.skipped {
                        tracing::debug!(vault_id, key = %entry.key.to_rel_path(), "sync entry skipped");
                    }
                }
                report.skipped
            }
            Err(EngineError::Cancelled) => return,
            Err(error) => {
                // A failed round says nothing about skipped entries; keep the last known set.
                tracing::info!(vault_id, %error, "sync round failed");
                return;
            }
        };
        // Round reports list skipped entries in key order.
        if skipped != self.previous_skips {
            if skipped.is_empty() {
                tracing::info!(vault_id, "sync skips cleared");
            } else {
                let examples: Vec<_> = skipped
                    .iter()
                    .take(3)
                    .map(|entry| (entry.key.to_rel_path(), &entry.reason))
                    .collect();
                tracing::warn!(
                    vault_id,
                    skipped = skipped.len(),
                    ?examples,
                    "sync skips changed"
                );
            }
            self.previous_skips = skipped;
        }
    }
}

async fn take_lock(context: &DaemonContext, vault_id: &str) -> Result<LockGuard, LockError> {
    let state_dir = context.state_dir.clone();
    let vault_id = vault_id.to_owned();
    let wait = context.config.lock_wait;
    tokio::task::spawn_blocking(move || lock_vault(&state_dir, &vault_id, wait))
        .await
        .map_err(io::Error::other)?
}

async fn refresh_filter_cache(context: &DaemonContext, vault_id: &str) {
    let index = Arc::clone(&context.engine.index);
    let filter_cache = context.filter_cache.clone();
    let id = vault_id.to_owned();
    let result =
        tokio::task::spawn_blocking(move || filter_cache.refresh_from_index(index.as_ref(), &id))
            .await
            .map_err(|error| index_task_error(&error))
            .and_then(std::convert::identity);
    if let Err(error) = result {
        tracing::debug!(vault_id, %error, "could not refresh vault filter cache");
    }
}

async fn vault_requested(requests: &mut Option<broadcast::Receiver<String>>, vault_id: &str) {
    while let Some(receiver) = requests {
        match receiver.recv().await {
            Ok(requested) if requested == vault_id => return,
            Ok(_) => {}
            Err(RecvError::Lagged(_)) => return,
            Err(RecvError::Closed) => *requests = None,
        }
    }
    pending::<()>().await;
}
