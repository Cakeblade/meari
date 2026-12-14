use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use meari_core::index::{IndexError, RoundRecord, VaultRecord};
use tokio::sync::watch;
use tokio::task::{Id, JoinError, JoinSet, spawn_blocking};
use tokio::time::{self, Instant};
use tokio_util::sync::CancellationToken;

use super::record::index_task_error;
use super::{DaemonContext, DaemonError, VaultExit, run_gc_loop, run_vault, sleep_until};
use crate::gc::SystemGcClock;
use crate::lock::{LockError, LockGuard, lock_daemon};
use crate::sync::EngineError;

pub(super) async fn run(context: Arc<DaemonContext>, shutdown: CancellationToken) {
    let (resumed, _receiver) = watch::channel(0u64);
    let mut supervisor = Supervisor {
        context,
        shutdown,
        resumed,
        tasks: JoinSet::new(),
        gc_tasks: JoinSet::new(),
        vaults_by_task: HashMap::new(),
        running: HashSet::new(),
        remote_mismatches: HashSet::new(),
    };
    supervisor.run().await;
}

pub(super) async fn take_lock(context: &DaemonContext) -> Result<LockGuard, DaemonError> {
    let state_dir = context.state_dir.clone();
    let wait = context.config.lock_wait;
    let result = spawn_blocking(move || lock_daemon(&state_dir, wait))
        .await
        .map_err(|error| DaemonError::Lock(io::Error::other(error)))?;
    match result {
        Ok(lock) => Ok(lock),
        Err(LockError::Busy) => Err(DaemonError::AlreadyRunning),
        Err(LockError::Io(error)) => Err(DaemonError::Lock(error)),
    }
}

pub(super) async fn clear_approval_requests(context: &DaemonContext) -> Result<usize, IndexError> {
    let inbox = Arc::clone(&context.inbox);
    spawn_blocking(move || inbox.clear_approval_requests())
        .await
        .map_err(|error| index_task_error(&error))?
}

struct Supervisor {
    context: Arc<DaemonContext>,
    shutdown: CancellationToken,
    resumed: watch::Sender<u64>,
    tasks: JoinSet<VaultExit>,
    gc_tasks: JoinSet<()>,
    vaults_by_task: HashMap<Id, String>,
    running: HashSet<String>,
    remote_mismatches: HashSet<String>,
}

impl Supervisor {
    async fn run(&mut self) {
        let mut previous = ClockSample::now();
        if let Some(schedule) = self.context.config.gc {
            self.gc_tasks.spawn(run_gc_loop(
                Arc::clone(&self.context),
                schedule,
                Arc::new(SystemGcClock::new()),
                self.shutdown.clone(),
                self.resumed.subscribe(),
            ));
        }
        self.refresh().await;
        loop {
            let next = previous
                .monotonic
                .checked_add(self.context.config.mailbox_interval);
            tokio::select! {
                biased;
                () = self.shutdown.cancelled() => break,
                Some(result) = self.tasks.join_next_with_id() => self.vault_exited(result),
                Some(result) = self.gc_tasks.join_next() => self.gc_exited(result),
                () = sleep_until(next) => {
                    let current = ClockSample::now();
                    if resumed_from_sleep(
                        current.wall.duration_since(previous.wall).ok(),
                        current.monotonic.duration_since(previous.monotonic),
                        self.context.config.resume_gap,
                    ) {
                        tracing::info!("detected resume from sleep");
                        self.resumed.send_modify(|generation| *generation += 1);
                    }
                    previous = current;
                    self.refresh().await;
                }
            }
        }
        self.wait_for_tasks().await;
    }

    async fn refresh(&mut self) {
        let shutdown = self.shutdown.clone();
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {}
            () = self.refresh_vaults() => {}
        }
    }

    async fn refresh_vaults(&mut self) {
        let vaults = match list_vaults(&self.context).await {
            Ok(vaults) => vaults,
            Err(error) => {
                tracing::warn!(%error, "could not list vaults");
                return;
            }
        };
        for vault in vaults {
            if self.shutdown.is_cancelled() {
                return;
            }
            if vault.remote != self.context.remote {
                // Remember the vault only once its record is written, so a failed write is
                // tried again on the next pass.
                if !self.remote_mismatches.contains(&vault.vault_id) {
                    let vault_id = vault.vault_id.clone();
                    if record_remote_mismatch(&self.context, vault).await {
                        self.remote_mismatches.insert(vault_id);
                    }
                }
            } else if !self.running.contains(&vault.vault_id) {
                self.start_vault(vault);
            }
        }
    }

    fn start_vault(&mut self, vault: VaultRecord) {
        let vault_id = vault.vault_id.clone();
        let task = self.tasks.spawn(run_vault(
            Arc::clone(&self.context),
            vault,
            self.shutdown.clone(),
            self.resumed.subscribe(),
        ));
        tracing::info!(vault_id, "started vault loop");
        self.running.insert(vault_id.clone());
        self.vaults_by_task.insert(task.id(), vault_id);
    }

    fn vault_exited(&mut self, result: Result<(Id, VaultExit), JoinError>) {
        let task_id = match &result {
            Ok((id, ..)) => *id,
            Err(error) => error.id(),
        };
        let Some(vault_id) = self.vaults_by_task.remove(&task_id) else {
            tracing::error!(%task_id, "finished task has no registered vault");
            return;
        };
        self.running.remove(&vault_id);
        match result {
            Ok((.., VaultExit::Removed)) => {
                tracing::info!(
                    vault_id,
                    "vault loop stopped after registration was removed"
                );
            }
            Ok((.., VaultExit::Shutdown)) if !self.shutdown.is_cancelled() => {
                tracing::error!(vault_id, "vault loop exited before shutdown");
            }
            Ok((.., VaultExit::Shutdown)) => {}
            Err(error) => {
                tracing::error!(vault_id, panicked = error.is_panic(), "vault loop failed");
            }
        }
    }

    fn gc_exited(&self, result: Result<(), JoinError>) {
        match result {
            Ok(()) if !self.shutdown.is_cancelled() => {
                tracing::error!("GC loop exited before shutdown");
            }
            Ok(()) => {}
            Err(error) => {
                tracing::error!(%error, panicked = error.is_panic(), "GC loop failed");
            }
        }
    }

    async fn wait_for_tasks(&mut self) {
        let grace = self.context.config.shutdown_grace;
        let drain = async {
            loop {
                tokio::select! {
                    Some(result) = self.tasks.join_next_with_id() => self.vault_exited(result),
                    Some(result) = self.gc_tasks.join_next() => self.gc_exited(result),
                    else => break,
                }
            }
        };
        if time::timeout(grace, drain).await.is_err() {
            if !self.tasks.is_empty() {
                tracing::warn!(remaining = self.tasks.len(), "vault shutdown grace elapsed");
            }
            if !self.gc_tasks.is_empty() {
                tracing::warn!("GC shutdown grace elapsed");
            }
        }
    }
}

async fn list_vaults(context: &DaemonContext) -> Result<Vec<VaultRecord>, IndexError> {
    let index = Arc::clone(&context.engine.index);
    spawn_blocking(move || index.list_vaults())
        .await
        .map_err(|error| index_task_error(&error))?
}

/// Records why the vault is skipped; `false` when the record could not be written.
async fn record_remote_mismatch(context: &DaemonContext, vault: VaultRecord) -> bool {
    let vault_id = vault.vault_id;
    let error = EngineError::RemoteMismatch {
        registered: vault.remote,
        configured: context.remote.clone(),
    };
    tracing::warn!(vault_id, %error, "skipping vault with mismatched remote");

    let index = Arc::clone(&context.engine.index);
    let id = vault_id.clone();
    let record = RoundRecord::Failed {
        message: error.to_string(),
    };
    let result = spawn_blocking(move || index.record_round(&id, &record))
        .await
        .map_err(|error| index_task_error(&error))
        .and_then(std::convert::identity);
    match result {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(vault_id, %error, "could not record vault remote mismatch");
            false
        }
    }
}

struct ClockSample {
    wall: SystemTime,
    monotonic: Instant,
}

impl ClockSample {
    fn now() -> Self {
        Self {
            wall: SystemTime::now(),
            monotonic: Instant::now(),
        }
    }
}

pub(super) fn resumed_from_sleep(
    wall_elapsed: Option<Duration>,
    monotonic_elapsed: Duration,
    gap: Duration,
) -> bool {
    let Some(threshold) = monotonic_elapsed.checked_add(gap) else {
        return false;
    };
    wall_elapsed.is_some_and(|wall| wall > threshold)
}
