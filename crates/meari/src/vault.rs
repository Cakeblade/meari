use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use meari_core::api::{
    ApiError, DefaultFilterRequest, ExclusionPatternRequest, RemoteVaultDto, TOKEN_HEADER,
};
use meari_core::builtin::{DefaultPathFilter, ExclusionRule};
use meari_core::index::{IndexError, RemoteIdentity, StateIndex as _, VaultRecord};
use meari_core::storage::StorageError;
use meari_engine::daemon::runtime::{RemoveVaultError, disconnect_vault};
use meari_engine::lock::LOCK_WAIT;
use meari_index::sqlite::SqliteStateIndex;
use reqwest::StatusCode;
use tokio_util::sync::CancellationToken;

use crate::args::{AddVault, ExcludeAction, ExcludeVault};
use crate::rules::remote::remote_vaults;
use crate::rules::vault::{self as rules, RegisterError, VaultPathError};
use crate::settings::{RemoteSettings, registration_remote};
use crate::web::ApiToken;
use crate::{CommandResult, Host, discovery, output_error, paths, state, timestamp};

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
        no_default_filter,
    } = input;
    let state_dir = state::required_dir(host, state_dir)?;
    let remote = registration_remote(host, &state_dir, endpoint, bucket).await?;
    rules::validate_cli_id(&vault_id)?;
    let local_path = tokio::task::spawn_blocking(move || {
        rules::validate_local_path(&path).map_err(|error| vault_path_message(&path, error))
    })
    .await
    .map_err(|error| format!("could not validate vault path: {error}"))??;
    let filter_preset = !no_default_filter;
    let (vault_id, local_path, remote) = tokio::task::spawn_blocking(move || {
        register(&state_dir, &vault_id, &local_path, &remote, filter_preset)?;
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
    filter_preset: bool,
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
    rules::register_with_filter(&index, vault_id, local_path, remote, filter_preset).map_err(
        |error| match error {
            RegisterError::Conflict(error)
            | RegisterError::InvalidPath(error)
            | RegisterError::Index(error) => error.to_string(),
        },
    )
}

pub(super) async fn list(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let state_dir = state::required_dir(host, state_dir)?;
    let vaults = load_registrations(state_dir).await?;
    write_list(stdout, &vaults).map_err(|error| output_error(&error))
}

async fn load_registrations(state_dir: PathBuf) -> CommandResult<Vec<VaultRecord>> {
    tokio::task::spawn_blocking(move || match state::open_existing(&state_dir)? {
        Some(index) => index.list_vaults().map_err(|error| error.to_string()),
        None => Ok(Vec::new()),
    })
    .await
    .map_err(|error| format!("could not list vaults: {error}"))?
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

pub(super) async fn remote(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let state_dir = state::resolve_dir(host, state_dir)?;
    let settings = RemoteSettings::load(host, state_dir.as_deref())
        .await?
        .remote_settings()?;
    let remote = RemoteIdentity::new(&settings.endpoint, &settings.bucket);
    let store = host
        .open_store(settings)
        .map_err(|error| format!("could not open remote store: {error}"))?;
    let objects = store.list("vaults/").await.map_err(|error| match error {
        StorageError::Unauthorized(_) => "the remote storage rejected authentication".to_owned(),
        error @ (StorageError::NotFound
        | StorageError::PreconditionFailed
        | StorageError::TransientNetwork(_)
        | StorageError::Other(_)) => format!("could not list remote vaults: {error}"),
    })?;
    let local = match state_dir {
        Some(state_dir) => load_registrations(state_dir).await?,
        None => Vec::new(),
    };
    let vaults = remote_vaults(&objects, &local, &remote);
    write_remote_list(stdout, &remote, &vaults).map_err(|error| output_error(&error))
}

fn write_remote_list(
    stdout: &mut dyn Write,
    remote: &RemoteIdentity,
    vaults: &[RemoteVaultDto],
) -> std::io::Result<()> {
    writeln!(
        stdout,
        "bucket {} at {}",
        remote.bucket(),
        remote.endpoint()
    )?;
    if vaults.is_empty() {
        return writeln!(stdout, "no vaults in the bucket");
    }
    for vault in vaults {
        writeln!(
            stdout,
            "{}\t{}\t{}\t{}",
            vault.vault_id,
            timestamp::format_utc_minute(vault.last_modified_ms),
            vault.manifest_size,
            vault.local_path.as_deref().unwrap_or("-")
        )?;
    }
    Ok(())
}

pub(super) async fn remove(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    vault_id: &str,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    rules::validate_cli_id(vault_id)?;
    let state_dir = state::required_dir(host, state_dir)?;
    let discovery_dir = state_dir.clone();
    let daemon = tokio::task::spawn_blocking(move || discovery::running_daemon(&discovery_dir))
        .await
        .map_err(|error| format!("could not read daemon state: {error}"))??;
    match daemon {
        Some((port, token)) => request_removal(port, &token, vault_id).await?,
        None => remove_directly(host, &state_dir, vault_id).await?,
    }
    writeln!(
        stdout,
        "removed {vault_id} from this device; its folder and the remote are kept"
    )
    .map_err(|error| output_error(&error))
}

async fn request_removal(port: u16, token: &ApiToken, vault_id: &str) -> CommandResult<()> {
    let client = discovery::http_client(Duration::from_secs(60))
        .map_err(|error| format!("could not build the vault removal HTTP client: {error}"))?;
    let response = client
        .delete(format!("http://127.0.0.1:{port}/api/v1/vaults/{vault_id}"))
        .header(TOKEN_HEADER, discovery::token_header(token)?)
        .send()
        .await
        .map_err(|error| removal_request_error(&error))?;
    let status = response.status();
    if status == StatusCode::NO_CONTENT {
        return Ok(());
    }
    if status == StatusCode::NOT_FOUND {
        return Err(not_registered(vault_id));
    }

    let failure = format!(
        "could not disconnect vault {vault_id} (HTTP {})",
        status.as_u16()
    );
    match response.json::<ApiError>().await {
        Ok(error) => {
            let message = discovery::redact_token(&error.message, token);
            Err(format!("{failure}: {message}"))
        }
        Err(error) if error.is_timeout() => Err(removal_request_error(&error)),
        Err(_) => Err(failure),
    }
}

fn removal_request_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "the vault removal request timed out; run meari vault list to check whether the vault was disconnected"
            .to_owned();
    }
    format!("could not request vault removal: {error}")
}

async fn remove_directly(host: &dyn Host, state_dir: &Path, vault_id: &str) -> CommandResult<()> {
    let index_dir = state_dir.to_owned();
    let index = tokio::task::spawn_blocking(move || state::open_existing(&index_dir))
        .await
        .map_err(|error| format!("could not open the state database: {error}"))??
        .ok_or_else(|| not_registered(vault_id))?;
    let cancel = CancellationToken::new();
    let running = disconnect_vault(
        Arc::new(index),
        Arc::new(DefaultPathFilter),
        state_dir,
        vault_id,
        LOCK_WAIT,
        &cancel,
    );
    tokio::pin!(running);
    let result = tokio::select! {
        biased;
        () = host.shutdown_signal() => {
            cancel.cancel();
            running.await
        }
        result = &mut running => result,
    };
    result.map_err(|error| match error {
        RemoveVaultError::NotFound(_) => not_registered(vault_id),
        RemoveVaultError::LockBusy(_) => {
            format!("vault {vault_id} is in use by another meari process; try again")
        }
        RemoveVaultError::ShuttingDown => "cancelled".to_owned(),
        error @ (RemoveVaultError::LoopDidNotStop(_)
        | RemoveVaultError::InProgress(_)
        | RemoveVaultError::Lock(_)
        | RemoveVaultError::Index(_)) => format!("could not disconnect vault {vault_id}: {error}"),
    })
}

pub(super) async fn exclude(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    input: ExcludeVault,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    rules::validate_cli_id(&input.vault_id)?;
    let state_dir = state::required_dir(host, state_dir)?;
    let Some(action) = input.action else {
        return list_exclusions(&state_dir, &input.vault_id, stdout).await;
    };
    let value = input
        .value
        .ok_or_else(|| "missing exclusion rule value".to_owned())?;
    let update = parse_exclusion_update(action, &value)?;

    let discovery_dir = state_dir.clone();
    let daemon = tokio::task::spawn_blocking(move || discovery::running_daemon(&discovery_dir))
        .await
        .map_err(|error| format!("could not read daemon state: {error}"))??;
    match daemon {
        Some((port, token)) => {
            update_exclusions_online(port, &token, &input.vault_id, &update).await?;
        }
        None => update_exclusions_offline(&state_dir, &input.vault_id, &update).await?,
    }
    write_exclusion_update(stdout, &input.vault_id, &update).map_err(|error| output_error(&error))
}

enum ExclusionUpdate {
    Add(String),
    Remove(String),
    DefaultFilter(bool),
}

fn parse_exclusion_update(action: ExcludeAction, value: &str) -> CommandResult<ExclusionUpdate> {
    match action {
        ExcludeAction::Add => {
            let rule = ExclusionRule::parse(value).map_err(|error| error.to_string())?;
            Ok(ExclusionUpdate::Add(rule.as_str().to_owned()))
        }
        ExcludeAction::Remove => {
            let rule = ExclusionRule::parse(value).map_err(|error| error.to_string())?;
            Ok(ExclusionUpdate::Remove(rule.as_str().to_owned()))
        }
        ExcludeAction::DefaultFilter => match value {
            "on" => Ok(ExclusionUpdate::DefaultFilter(true)),
            "off" => Ok(ExclusionUpdate::DefaultFilter(false)),
            _ => Err("default-filter expects 'on' or 'off'".to_owned()),
        },
    }
}

async fn list_exclusions(
    state_dir: &Path,
    vault_id: &str,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let index_dir = state_dir.to_owned();
    let id = vault_id.to_owned();
    let (vault, mut rules) = tokio::task::spawn_blocking(move || {
        let index = state::open_existing(&index_dir)?.ok_or_else(|| not_registered(&id))?;
        index
            .vault_filter(&id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| not_registered(&id))
    })
    .await
    .map_err(|error| format!("could not read vault exclusions: {error}"))??;

    rules.sort();
    write_exclusions(stdout, vault.filter_preset, &rules).map_err(|error| output_error(&error))
}

fn write_exclusions(
    stdout: &mut dyn Write,
    filter_preset: bool,
    rules: &[String],
) -> std::io::Result<()> {
    let mode = if filter_preset { "on" } else { "off" };
    writeln!(stdout, "default filter: {mode}")?;
    if rules.is_empty() {
        return writeln!(stdout, "no user exclusion rules");
    }
    for rule in rules {
        writeln!(stdout, "{rule}")?;
    }
    Ok(())
}

async fn update_exclusions_online(
    port: u16,
    token: &ApiToken,
    vault_id: &str,
    update: &ExclusionUpdate,
) -> CommandResult<()> {
    let client = discovery::http_client(Duration::from_secs(10))
        .map_err(|error| format!("could not build the exclusion HTTP client: {error}"))?;
    let request = match update {
        ExclusionUpdate::Add(pattern) => client
            .post(format!(
                "http://127.0.0.1:{port}/api/v1/vaults/{vault_id}/exclusions/add"
            ))
            .json(&ExclusionPatternRequest {
                pattern: pattern.clone(),
            }),
        ExclusionUpdate::Remove(pattern) => client
            .post(format!(
                "http://127.0.0.1:{port}/api/v1/vaults/{vault_id}/exclusions/remove"
            ))
            .json(&ExclusionPatternRequest {
                pattern: pattern.clone(),
            }),
        ExclusionUpdate::DefaultFilter(use_default_filter) => client
            .post(format!(
                "http://127.0.0.1:{port}/api/v1/vaults/{vault_id}/exclusions/default-filter"
            ))
            .json(&DefaultFilterRequest {
                use_default_filter: *use_default_filter,
            }),
    };
    let response = request
        .header(TOKEN_HEADER, discovery::token_header(token)?)
        .send()
        .await
        .map_err(|error| format!("could not update vault exclusions: {error}"))?;
    let status = response.status();
    if status == StatusCode::OK {
        return Ok(());
    }
    if status == StatusCode::NOT_FOUND {
        return Err(not_registered(vault_id));
    }

    let failure = format!(
        "could not update exclusions for vault {vault_id} (HTTP {})",
        status.as_u16()
    );
    match response.json::<ApiError>().await {
        Ok(error) => Err(format!(
            "{failure}: {}",
            discovery::redact_token(&error.message, token)
        )),
        Err(_) => Err(failure),
    }
}

async fn update_exclusions_offline(
    state_dir: &Path,
    vault_id: &str,
    update: &ExclusionUpdate,
) -> CommandResult<()> {
    let index_dir = state_dir.to_owned();
    let id = vault_id.to_owned();
    let action = match update {
        ExclusionUpdate::Add(pattern) => ExclusionUpdate::Add(pattern.clone()),
        ExclusionUpdate::Remove(pattern) => ExclusionUpdate::Remove(pattern.clone()),
        ExclusionUpdate::DefaultFilter(mode) => ExclusionUpdate::DefaultFilter(*mode),
    };
    tokio::task::spawn_blocking(move || {
        let index = state::open_existing(&index_dir)?.ok_or_else(|| not_registered(&id))?;
        let result = match &action {
            ExclusionUpdate::Add(pattern) => index.add_exclusion(&id, pattern),
            ExclusionUpdate::Remove(pattern) => index.remove_exclusion(&id, pattern),
            ExclusionUpdate::DefaultFilter(use_default_filter) => {
                index.set_filter_preset(&id, *use_default_filter)
            }
        };
        result.map_err(|error| match error {
            IndexError::VaultNotFound(_) => not_registered(&id),
            other @ (IndexError::OverlappingVaultPath(_)
            | IndexError::InvalidVaultPath(_)
            | IndexError::VaultAlreadyExists(_)
            | IndexError::IssueNotFound(_)
            | IndexError::IssueClosed { .. }
            | IndexError::IssueActionNotAllowed { .. }
            | IndexError::InvalidExclusionRule(_)
            | IndexError::ExclusionLimitExceeded { .. }
            | IndexError::Backend(_)) => other.to_string(),
        })
    })
    .await
    .map_err(|error| format!("could not update vault exclusions: {error}"))?
}

fn write_exclusion_update(
    stdout: &mut dyn Write,
    vault_id: &str,
    update: &ExclusionUpdate,
) -> std::io::Result<()> {
    match update {
        ExclusionUpdate::Add(pattern) => {
            writeln!(stdout, "added exclusion rule {pattern} to {vault_id}")
        }
        ExclusionUpdate::Remove(pattern) => {
            writeln!(stdout, "removed exclusion rule {pattern} from {vault_id}")
        }
        ExclusionUpdate::DefaultFilter(use_default_filter) => {
            let mode = if *use_default_filter { "on" } else { "off" };
            writeln!(stdout, "default filter for {vault_id}: {mode}")
        }
    }
}

fn not_registered(vault_id: &str) -> String {
    format!("vault {vault_id} is not registered")
}
