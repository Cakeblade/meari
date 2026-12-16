use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use meari_core::index::{IndexError, RemoteIdentity, StateIndex};
use meari_core::names::is_valid_vault_id;

pub(crate) use crate::paths::validate_state_dir;
use crate::paths::without_extended_prefix;

#[derive(Debug)]
pub(crate) struct InvalidVaultId;

#[derive(Debug)]
pub(crate) enum VaultPathError {
    Empty,
    Resolve(io::Error),
    Metadata(io::Error),
    NotDirectory,
    NotAbsolute(PathBuf),
    NonUtf8(OsString),
}

#[derive(Debug)]
pub(crate) enum RegisterError {
    Conflict(IndexError),
    InvalidPath(IndexError),
    Index(IndexError),
}

pub(crate) fn validate_cli_id(vault_id: &str) -> crate::CommandResult<()> {
    validate_id(vault_id).map_err(|_| {
        format!("invalid vault id {vault_id:?}: use 1 to 64 characters from a-z, 0-9, _ and -")
    })
}

pub(crate) fn validate_id(vault_id: &str) -> Result<(), InvalidVaultId> {
    is_valid_vault_id(vault_id)
        .then_some(())
        .ok_or(InvalidVaultId)
}

pub(crate) fn validate_local_path(path: &Path) -> Result<String, VaultPathError> {
    if path.as_os_str().is_empty() {
        return Err(VaultPathError::Empty);
    }
    let canonical = fs::canonicalize(path).map_err(VaultPathError::Resolve)?;
    let metadata = fs::metadata(&canonical).map_err(VaultPathError::Metadata)?;
    if !metadata.is_dir() {
        return Err(VaultPathError::NotDirectory);
    }
    let canonical = without_extended_prefix(canonical);
    if !canonical.is_absolute() {
        return Err(VaultPathError::NotAbsolute(canonical));
    }
    canonical
        .into_os_string()
        .into_string()
        .map_err(VaultPathError::NonUtf8)
}

pub(crate) fn register_with_filter(
    index: &dyn StateIndex,
    vault_id: &str,
    local_path: &str,
    remote: &RemoteIdentity,
    filter_preset: bool,
) -> Result<(), RegisterError> {
    index
        .register_vault_with_filter(vault_id, local_path, remote, filter_preset)
        .map_err(|error| match error {
            IndexError::VaultAlreadyExists(_) | IndexError::OverlappingVaultPath(_) => {
                RegisterError::Conflict(error)
            }
            IndexError::InvalidVaultPath(_) => RegisterError::InvalidPath(error),
            IndexError::VaultNotFound(_)
            | IndexError::IssueNotFound(_)
            | IndexError::IssueClosed { .. }
            | IndexError::IssueActionNotAllowed { .. }
            | IndexError::InvalidExclusionRule(_)
            | IndexError::ExclusionLimitExceeded { .. }
            | IndexError::Backend(_) => RegisterError::Index(error),
        })
}
