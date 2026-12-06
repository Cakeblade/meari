use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use meari_core::index::RemoteIdentity;
use meari_core::model::{TrashEntry, join_rel_path, split_rel_path};
use meari_engine::restore::{RestoreError, RestoreOptions, RestoreStatus, TrashRef};
use meari_engine::sync::SyncEngine;
use meari_storage::s3::S3Config;
use tokio_util::sync::CancellationToken;

use crate::{
    CommandResult, EXIT_ERROR, EXIT_OK, Host, config, output_error, state, sync, timestamp,
};

pub(super) async fn list(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    vault_id: &str,
    dir: &str,
    limit: usize,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    config::validate_vault_id(vault_id)?;
    let state_dir = state::required_dir(host, state_dir)?;
    let settings = config::inspect_settings(host)?;
    let (engine, remote) = open_engine(host, state_dir, vault_id, settings).await?;
    let listing = engine
        .list_trash(vault_id, &remote)
        .await
        .map_err(|error| list_error(&error))?;
    write_list(stdout, &listing.entries, dir, limit)
}

fn write_list(
    stdout: &mut dyn Write,
    entries: &[TrashEntry],
    dir: &str,
    limit: usize,
) -> CommandResult<()> {
    let total_count = entries.len();
    let total_bytes: u128 = entries.iter().map(|entry| u128::from(entry.size)).sum();
    let prefix = format!("{dir}/");
    let matches = entries.iter().filter(|entry| {
        dir.is_empty() || entry.original_parent == dir || entry.original_parent.starts_with(&prefix)
    });
    let matched_count = matches.clone().count();
    let shown = limit.min(matched_count);
    let under = if dir.is_empty() {
        String::new()
    } else {
        format!(" under {dir}")
    };
    writeln!(
        stdout,
        "trash: {total_count} items, {total_bytes} bytes; showing {shown} of {matched_count}{under}"
    )
    .map_err(|error| output_error(&error))?;
    for entry in matches.take(limit) {
        let deleted_at = timestamp::format_utc(entry.deleted_at_ms)?;
        let path = join_rel_path(&entry.original_parent, &entry.original_name);
        writeln!(
            stdout,
            "{deleted_at} {} {} {} {path}",
            entry.deleted_at_ms,
            entry.size,
            entry.blob_hash.short_hex()
        )
        .map_err(|error| output_error(&error))?;
    }
    Ok(())
}

pub(super) async fn restore(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    vault_id: &str,
    paths: &[String],
    deleted_at: Option<i64>,
    stdout: &mut dyn Write,
) -> CommandResult<u8> {
    config::validate_vault_id(vault_id)?;
    let state_dir = state::required_dir(host, state_dir)?;
    let (settings, device_name) = config::sync_settings(host)?;
    let (engine, remote) = open_engine(host, state_dir, vault_id, settings).await?;
    let listing = engine
        .list_trash(vault_id, &remote)
        .await
        .map_err(|error| list_error(&error))?;
    let (targets, found) = restore_targets(&listing.entries, paths, deleted_at);
    let items = if targets.is_empty() {
        Vec::new()
    } else {
        let options = RestoreOptions {
            device_name,
            remote,
        };
        engine
            .restore_from_trash(vault_id, &options, &targets, &CancellationToken::new())
            .await
            .map_err(|error| restore_error(&error))?
            .items
    };

    let mut items = items.into_iter();
    let mut code = EXIT_OK;
    for (path, found) in paths.iter().zip(found) {
        let status = if found {
            items
                .next()
                .ok_or_else(|| format!("missing restore result for {path}"))?
                .status
        } else {
            RestoreStatus::NotFound
        };
        write_status(stdout, path, &status).map_err(|error| output_error(&error))?;
        if !matches!(
            status,
            RestoreStatus::Restored { .. } | RestoreStatus::AlreadyPresent { .. }
        ) {
            code = EXIT_ERROR;
        }
    }
    Ok(code)
}

fn restore_targets(
    entries: &[TrashEntry],
    paths: &[String],
    deleted_at: Option<i64>,
) -> (Vec<TrashRef>, Vec<bool>) {
    let mut targets = Vec::new();
    let mut found = Vec::with_capacity(paths.len());
    for path in paths {
        let target = find_target(entries, path, deleted_at);
        found.push(target.is_some());
        if let Some(target) = target {
            targets.push(target);
        }
    }
    (targets, found)
}

fn find_target(entries: &[TrashEntry], path: &str, deleted_at: Option<i64>) -> Option<TrashRef> {
    let key = split_rel_path(path)?;
    // The engine lists the newest deletions first.
    let entry = entries.iter().find(|entry| {
        entry.original_parent == key.parent_dir
            && entry.original_name == key.name
            && deleted_at.is_none_or(|ms| entry.deleted_at_ms == ms)
    })?;
    Some(TrashRef {
        original_parent: key.parent_dir,
        original_name: key.name,
        deleted_at_ms: entry.deleted_at_ms,
    })
}

fn write_status(stdout: &mut dyn Write, path: &str, status: &RestoreStatus) -> io::Result<()> {
    match status {
        RestoreStatus::Restored { key } => {
            writeln!(stdout, "restored {path} -> {}", key.to_rel_path())
        }
        RestoreStatus::AlreadyPresent { key } => {
            writeln!(stdout, "already present {path} at {}", key.to_rel_path())
        }
        RestoreStatus::NotFound => writeln!(stdout, "not found {path}"),
        RestoreStatus::PathBlocked { key } => {
            writeln!(stdout, "blocked {path} by {}", key.to_rel_path())
        }
        RestoreStatus::BlobMissing => writeln!(stdout, "blob missing {path}"),
    }
}

async fn open_engine(
    host: &dyn Host,
    state_dir: PathBuf,
    vault_id: &str,
    settings: S3Config,
) -> CommandResult<(SyncEngine, RemoteIdentity)> {
    let remote = RemoteIdentity::new(&settings.endpoint, &settings.bucket);
    let configured = remote.clone();
    let vault_id = vault_id.to_owned();
    let index = tokio::task::spawn_blocking(move || {
        let missing = || format!("vault {vault_id} is not registered; run meari vault add");
        let index = state::open_existing(&state_dir)?.ok_or_else(missing)?;
        let vault = state::registered_vault(&index, &vault_id)?.ok_or_else(missing)?;
        state::check_remote(&vault.remote, &configured)?;
        Ok::<_, String>(index)
    })
    .await
    .map_err(|error| format!("could not look up vault: {error}"))??;
    let store = host
        .open_store(settings)
        .map_err(|error| format!("could not open remote store: {error}"))?;
    Ok((sync::engine(Arc::new(index), store), remote))
}

/// Reading the trash changes nothing, so a storage error needs no further guidance.
fn list_error(error: &RestoreError) -> String {
    if let RestoreError::RemoteMismatch {
        registered,
        configured,
    } = error
    {
        return state::remote_mismatch(registered, configured);
    }
    error.to_string()
}

fn restore_error(error: &RestoreError) -> String {
    match error {
        RestoreError::RemoteMismatch {
            registered,
            configured,
        } => state::remote_mismatch(registered, configured),
        RestoreError::Storage(_) => {
            format!("{error}; the trash may or may not have changed; run meari trash list to check")
        }
        RestoreError::InvalidDeviceName { .. }
        | RestoreError::VaultNotFound(_)
        | RestoreError::Codec(_)
        | RestoreError::Index(_)
        | RestoreError::CommitContention { .. }
        | RestoreError::Cancelled => error.to_string(),
    }
}
