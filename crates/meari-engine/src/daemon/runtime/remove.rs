use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use meari_core::builtin::{ExclusionRule, VaultPathFilter};
use meari_core::daemon::PathFilter;
use meari_core::index::{IndexError, StateIndex, VaultRecord};
use thiserror::Error;
use tokio::task::spawn_blocking;
use tokio_util::sync::CancellationToken;

use super::record::index_task_error;
use crate::local::cleanup::cleanup_vault_temporaries;
use crate::lock::{LockError, lock_vault};

/// Why a vault could not be disconnected.
#[derive(Debug, Error)]
pub enum RemoveVaultError {
    /// No vault with the given ID is registered in the state index.
    #[error("vault {0} is not registered")]
    NotFound(String),
    /// The active vault loop failed to exit within the removal timeout.
    #[error("vault {0} did not stop in time")]
    LoopDidNotStop(String),
    /// Another process holds the exclusive vault lock.
    #[error("vault {0} is locked by another process")]
    LockBusy(String),
    /// A removal request for this vault is already running.
    #[error("vault {0} is already being removed")]
    InProgress(String),
    /// The daemon supervisor is shutting down and cannot process removals.
    #[error("the daemon is shutting down")]
    ShuttingDown,
    /// Taking the vault lock file failed with an I/O error.
    #[error("could not take the vault lock: {0}")]
    Lock(#[source] io::Error),
    /// Reading or updating the state index failed.
    #[error("state database error: {0}")]
    Index(#[source] IndexError),
}

/// Locks the vault, cleans up leftover engine temporaries, and removes its registration.
pub async fn disconnect_vault(
    index: Arc<dyn StateIndex>,
    filter: Arc<dyn PathFilter>,
    state_dir: &Path,
    vault_id: &str,
    lock_wait: Duration,
    cancel: &CancellationToken,
) -> Result<(), RemoveVaultError> {
    let state_dir = state_dir.to_owned();
    let vault_id = vault_id.to_owned();
    let cancel = cancel.clone();
    spawn_blocking(move || {
        registered_vault(index.as_ref(), &vault_id, &cancel)?;
        let _lock = lock_vault(&state_dir, &vault_id, lock_wait).map_err(|error| match error {
            LockError::Busy => RemoveVaultError::LockBusy(vault_id.clone()),
            LockError::Io(error) => RemoveVaultError::Lock(error),
        })?;
        let (vault, raw_rules) = registered_vault_filter(index.as_ref(), &vault_id, &cancel)?;
        let rules = raw_rules
            .iter()
            .map(|raw| ExclusionRule::parse(raw))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| RemoveVaultError::Index(error.into()))?;
        let vault_filter = VaultPathFilter::with_default(vault.filter_preset, rules, filter);
        cleanup_vault_temporaries(
            &vault_id,
            Path::new(&vault.local_path),
            &vault_filter,
            &cancel,
        )
        .map_err(|_cancelled| RemoveVaultError::ShuttingDown)?;
        check_cancelled(&cancel)?;
        index.remove_vault(&vault_id).map_err(remove_index_error)
    })
    .await
    .map_err(|error| RemoveVaultError::Index(index_task_error(&error)))?
}

fn registered_vault(
    index: &dyn StateIndex,
    vault_id: &str,
    cancel: &CancellationToken,
) -> Result<VaultRecord, RemoveVaultError> {
    check_cancelled(cancel)?;
    index
        .get_vault(vault_id)
        .map_err(remove_index_error)?
        .ok_or_else(|| RemoveVaultError::NotFound(vault_id.to_owned()))
}

fn registered_vault_filter(
    index: &dyn StateIndex,
    vault_id: &str,
    cancel: &CancellationToken,
) -> Result<(VaultRecord, Vec<String>), RemoveVaultError> {
    check_cancelled(cancel)?;
    index
        .vault_filter(vault_id)
        .map_err(remove_index_error)?
        .ok_or_else(|| RemoveVaultError::NotFound(vault_id.to_owned()))
}

fn check_cancelled(cancel: &CancellationToken) -> Result<(), RemoveVaultError> {
    if cancel.is_cancelled() {
        return Err(RemoveVaultError::ShuttingDown);
    }
    Ok(())
}

fn remove_index_error(error: IndexError) -> RemoveVaultError {
    match error {
        IndexError::VaultNotFound(id) => RemoveVaultError::NotFound(id),
        error @ (IndexError::OverlappingVaultPath(..)
        | IndexError::InvalidVaultPath(..)
        | IndexError::VaultAlreadyExists(..)
        | IndexError::IssueNotFound(..)
        | IndexError::IssueClosed { .. }
        | IndexError::IssueActionNotAllowed { .. }
        | IndexError::InvalidExclusionRule(..)
        | IndexError::ExclusionLimitExceeded { .. }
        | IndexError::Backend(..)) => RemoveVaultError::Index(error),
    }
}
