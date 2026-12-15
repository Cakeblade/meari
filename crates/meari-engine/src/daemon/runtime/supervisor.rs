use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use meari_core::index::{IndexError, RoundRecord, VaultRecord};
use tokio::sync::{mpsc, watch};
use tokio::task::{Id, JoinError, JoinSet, spawn_blocking};
use tokio::time::{self, Instant};
use tokio_util::sync::CancellationToken;

use super::record::index_task_error;
use super::{
    DaemonContext, DaemonError, RemovalReply, RemovalRequest, RemoveVaultError, VaultExit,
    disconnect_vault, run_gc_loop, run_vault, sleep_until,
};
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
        removal_tasks: JoinSet::new(),
        gc_tasks: JoinSet::new(),
        vaults_by_task: HashMap::new(),
        vaults: HashMap::new(),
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
    removal_tasks: JoinSet<Result<(), RemoveVaultError>>,
    gc_tasks: JoinSet<()>,
    vaults_by_task: HashMap<Id, String>,
    vaults: HashMap<String, VaultState>,
    remote_mismatches: HashSet<String>,
}

enum VaultState {
    Running {
        cancel: CancellationToken,
    },
    Stopping {
        cancel: CancellationToken,
        deadline: Option<Instant>,
        reply: RemovalReply,
    },
    WindingDown {
        cancel: CancellationToken,
    },
    Finalizing {
        reply: RemovalReply,
    },
}

impl Supervisor {
    async fn run(&mut self) {
        let mut requests = self.context.removals.attach();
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
            let removal_deadline = Self::next_removal_deadline(&self.vaults);
            tokio::select! {
                biased;
                () = self.shutdown.cancelled() => break,
                Some(result) = self.tasks.join_next_with_id() => self.vault_exited(result).await,
                Some(result) = self.removal_tasks.join_next_with_id() => self.finalization_exited(result),
                Some(result) = self.gc_tasks.join_next() => self.gc_exited(result),
                Some(request) = requests.recv() => self.request_removal(request),
                () = sleep_until(removal_deadline.map(|(_, at)| at)) => {
                    if let Some((vault_id, _)) = removal_deadline {
                        self.removal_timed_out(vault_id.to_owned());
                    }
                }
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
        self.stop_removals(requests);
        self.wait_for_tasks().await;
    }

    fn next_removal_deadline(vaults: &HashMap<String, VaultState>) -> Option<(&str, Instant)> {
        vaults
            .iter()
            .filter_map(|(vault_id, state)| match state {
                VaultState::Stopping { deadline, .. } => deadline.map(|at| (vault_id.as_str(), at)),
                VaultState::Running { .. }
                | VaultState::WindingDown { .. }
                | VaultState::Finalizing { .. } => None,
            })
            .min_by_key(|&(_, at)| at)
    }

    async fn vault_exited(&mut self, result: Result<(Id, VaultExit), JoinError>) {
        let Some(vault_id) = self.take_task_vault(&result) else {
            return;
        };
        if matches!(result, Ok((_, VaultExit::Removed))) {
            remove_filter_cache(&self.context, &vault_id).await;
        }
        match self.vaults.remove(&vault_id) {
            Some(VaultState::Running { .. }) => self.log_vault_exit(&vault_id, result),
            Some(VaultState::Stopping { reply, .. }) => {
                if let Err(error) = result {
                    tracing::error!(vault_id, panicked = error.is_panic(), "vault loop failed");
                }
                if self.shutdown.is_cancelled() {
                    let _sent = reply.send(Err(RemoveVaultError::ShuttingDown));
                } else {
                    self.start_finalization(vault_id, reply);
                }
            }
            // Shutdown has already removed the Stopping entries.
            Some(VaultState::WindingDown { .. }) | None => {}
            Some(VaultState::Finalizing { .. }) => {
                tracing::error!(vault_id, "vault loop exited during finalization");
            }
        }
    }

    fn take_task_vault<T>(&mut self, result: &Result<(Id, T), JoinError>) -> Option<String> {
        let task_id = result.as_ref().map_or_else(JoinError::id, |(id, _)| *id);
        let vault_id = self.vaults_by_task.remove(&task_id);
        if vault_id.is_none() {
            tracing::error!(%task_id, "finished task has no registered vault");
        }
        vault_id
    }

    fn log_vault_exit(&self, vault_id: &str, result: Result<(Id, VaultExit), JoinError>) {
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

    fn start_finalization(&mut self, vault_id: String, reply: RemovalReply) {
        self.vaults
            .insert(vault_id.clone(), VaultState::Finalizing { reply });
        let context = Arc::clone(&self.context);
        let shutdown = self.shutdown.clone();
        let id = vault_id.clone();
        let task = self.removal_tasks.spawn(async move {
            let result = disconnect_vault(
                Arc::clone(&context.engine.index),
                Arc::clone(&context.engine.path_filter),
                &context.state_dir,
                &id,
                context.config.lock_wait,
                &shutdown,
            )
            .await;
            if result.is_ok() {
                remove_filter_cache(&context, &id).await;
            }
            result
        });
        self.vaults_by_task.insert(task.id(), vault_id);
    }

    fn finalization_exited(
        &mut self,
        result: Result<(Id, Result<(), RemoveVaultError>), JoinError>,
    ) {
        let Some(vault_id) = self.take_task_vault(&result) else {
            return;
        };
        let Some(VaultState::Finalizing { reply }) = self.vaults.remove(&vault_id) else {
            tracing::error!(vault_id, "finished removal has no finalizing vault");
            return;
        };
        self.remote_mismatches.remove(&vault_id);
        let result = match result {
            Ok((_, result)) => result,
            Err(error) => Err(RemoveVaultError::Index(index_task_error(&error))),
        };
        let _sent = reply.send(result);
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

    fn request_removal(&mut self, RemovalRequest { vault_id, reply }: RemovalRequest) {
        let Some(state) = self.vaults.get_mut(&vault_id) else {
            self.start_finalization(vault_id, reply);
            return;
        };
        match state {
            VaultState::Running { cancel } | VaultState::WindingDown { cancel } => {
                cancel.cancel();
                *state = VaultState::Stopping {
                    cancel: cancel.clone(),
                    deadline: Instant::now().checked_add(self.context.config.removal_wait),
                    reply,
                };
            }
            VaultState::Stopping { .. } | VaultState::Finalizing { .. } => {
                let _sent = reply.send(Err(RemoveVaultError::InProgress(vault_id)));
            }
        }
    }

    fn removal_timed_out(&mut self, vault_id: String) {
        if let Some(VaultState::Stopping { cancel, reply, .. }) = self.vaults.remove(&vault_id) {
            self.vaults
                .insert(vault_id.clone(), VaultState::WindingDown { cancel });
            let _sent = reply.send(Err(RemoveVaultError::LoopDidNotStop(vault_id)));
        }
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
            if matches!(
                self.vaults.get(&vault.vault_id),
                Some(
                    VaultState::Stopping { .. }
                        | VaultState::WindingDown { .. }
                        | VaultState::Finalizing { .. }
                )
            ) {
                continue;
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
            } else if !self.vaults.contains_key(&vault.vault_id) {
                self.start_vault(vault);
            }
        }
    }

    fn start_vault(&mut self, vault: VaultRecord) {
        let vault_id = vault.vault_id.clone();
        let cancel = self.shutdown.child_token();
        let task = self.tasks.spawn(run_vault(
            Arc::clone(&self.context),
            vault,
            cancel.clone(),
            self.resumed.subscribe(),
        ));
        tracing::info!(vault_id, "started vault loop");
        self.vaults
            .insert(vault_id.clone(), VaultState::Running { cancel });
        self.vaults_by_task.insert(task.id(), vault_id);
    }

    fn stop_removals(&mut self, mut requests: mpsc::Receiver<RemovalRequest>) {
        self.context.removals.detach();
        requests.close();
        while let Ok(request) = requests.try_recv() {
            let _sent = request.reply.send(Err(RemoveVaultError::ShuttingDown));
        }
        for (_, state) in self
            .vaults
            .extract_if(|_, state| matches!(state, VaultState::Stopping { .. }))
        {
            if let VaultState::Stopping { reply, .. } = state {
                let _sent = reply.send(Err(RemoveVaultError::ShuttingDown));
            }
        }
    }

    async fn wait_for_tasks(&mut self) {
        let grace = self.context.config.shutdown_grace;
        let drain = async {
            loop {
                tokio::select! {
                    Some(result) = self.tasks.join_next_with_id() => self.vault_exited(result).await,
                    Some(result) = self.removal_tasks.join_next_with_id() => self.finalization_exited(result),
                    Some(result) = self.gc_tasks.join_next() => self.gc_exited(result),
                    else => break,
                }
            }
        };
        if time::timeout(grace, drain).await.is_err() {
            if !self.tasks.is_empty() {
                tracing::warn!(remaining = self.tasks.len(), "vault shutdown grace elapsed");
            }
            if !self.removal_tasks.is_empty() {
                tracing::warn!(
                    remaining = self.removal_tasks.len(),
                    "removal shutdown grace elapsed"
                );
            }
            if !self.gc_tasks.is_empty() {
                tracing::warn!("GC shutdown grace elapsed");
            }
        }
    }
}

async fn list_vaults(context: &DaemonContext) -> Result<Vec<VaultRecord>, IndexError> {
    let index = Arc::clone(&context.engine.index);
    let filter_cache = context.filter_cache.clone();
    let expected_remote = context.remote.clone();
    spawn_blocking(move || {
        let vaults = index.list_vaults()?;
        for vault in &vaults {
            if vault.remote == expected_remote
                && let Err(error) = filter_cache.refresh_from_index(index.as_ref(), &vault.vault_id)
            {
                tracing::debug!(
                    vault_id = vault.vault_id,
                    %error,
                    "could not refresh vault filter cache"
                );
            }
        }
        Ok(vaults)
    })
    .await
    .map_err(|error| index_task_error(&error))?
}

async fn remove_filter_cache(context: &DaemonContext, vault_id: &str) {
    let filter_cache = context.filter_cache.clone();
    let id = vault_id.to_owned();
    if let Err(error) = spawn_blocking(move || filter_cache.remove(&id)).await {
        tracing::warn!(vault_id, %error, "could not clear vault filter cache");
    }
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
