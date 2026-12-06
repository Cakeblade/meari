use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use meari_core::index::{RemoteIdentity, StateIndex as _, VaultRecord};
use meari_index::sqlite::SqliteStateIndex;

use crate::args::AddVault;
use crate::rules::vault::{self as rules, RegisterError, VaultPathError};
use crate::{CommandResult, Host, config, output_error, paths, state};

pub(super) async fn add(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    input: AddVault,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let AddVault {
        vault_id,
        path,
        endpoint,
        bucket,
    } = input;
    config::validate_vault_id(&vault_id)?;
    let remote = config::registration_remote(host, endpoint, bucket)?;
    let local_path = tokio::task::spawn_blocking(move || {
        rules::validate_local_path(&path).map_err(|error| vault_path_message(&path, error))
    })
    .await
    .map_err(|error| format!("could not validate vault path: {error}"))??;
    let state_dir = state::required_dir(host, state_dir)?;
    let (vault_id, local_path, remote) = tokio::task::spawn_blocking(move || {
        register(&state_dir, &vault_id, &local_path, &remote)?;
        Ok::<_, String>((vault_id, local_path, remote))
    })
    .await
    .map_err(|error| format!("could not register vault: {error}"))??;
    writeln!(
        stdout,
        "registered {vault_id}: {local_path} ({}, bucket {})",
        remote.endpoint(),
        remote.bucket(),
    )
    .map_err(|error| output_error(&error))
}

fn vault_path_message(path: &Path, error: VaultPathError) -> String {
    match error {
        VaultPathError::Empty => "vault path is empty".to_owned(),
        VaultPathError::Resolve(error) => {
            format!("could not resolve vault path {}: {error}", path.display())
        }
        VaultPathError::Metadata(error) => {
            format!("could not read vault path {}: {error}", path.display())
        }
        VaultPathError::NotDirectory => {
            format!("vault path is not a directory: {}", path.display())
        }
        VaultPathError::NotAbsolute(path) => {
            format!("vault path is not absolute: {}", path.display())
        }
        VaultPathError::NonUtf8(path) => {
            format!("vault path must be valid UTF-8: {}", path.to_string_lossy())
        }
    }
}

fn register(
    state_dir: &Path,
    vault_id: &str,
    local_path: &str,
    remote: &RemoteIdentity,
) -> CommandResult<()> {
    let state_dir = paths::state_outside_vault(state_dir, Path::new(local_path))?;
    fs::create_dir_all(&state_dir).map_err(|error| {
        format!(
            "could not create state directory {}: {error}",
            state_dir.display()
        )
    })?;
    let index =
        SqliteStateIndex::open(state_dir.join("state.db")).map_err(|error| error.to_string())?;
    rules::register(&index, vault_id, local_path, remote).map_err(|error| match error {
        RegisterError::Conflict(error)
        | RegisterError::InvalidPath(error)
        | RegisterError::Index(error) => error.to_string(),
    })
}

pub(super) async fn list(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let state_dir = state::required_dir(host, state_dir)?;
    let vaults = tokio::task::spawn_blocking(move || match state::open_existing(&state_dir)? {
        Some(index) => index.list_vaults().map_err(|error| error.to_string()),
        None => Ok(Vec::new()),
    })
    .await
    .map_err(|error| format!("could not list vaults: {error}"))??;
    write_list(stdout, &vaults).map_err(|error| output_error(&error))
}

fn write_list(stdout: &mut dyn Write, vaults: &[VaultRecord]) -> std::io::Result<()> {
    if vaults.is_empty() {
        return writeln!(stdout, "no vaults registered");
    }
    for vault in vaults {
        writeln!(
            stdout,
            "{}\t{}\t{}\t{}\t{}",
            vault.vault_id,
            vault.local_path,
            vault.remote.endpoint(),
            vault.remote.bucket(),
            vault.last_etag.as_deref().unwrap_or("-")
        )?;
    }
    Ok(())
}
