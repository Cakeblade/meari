//! JSON endpoints for daemon status and vaults.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use meari_core::api::{
    ActiveTransfers, ApiErrorCode, ConnectVaultRequest, DaemonState, DaemonStatusResponse,
    RemoteVaultDto, RemoteVaultListResponse, VaultListResponse, VaultStatusDto,
};
use meari_core::index::{InboxIssue, IssueKind, VaultRecord, VaultState};
use meari_core::storage::StorageError;
use meari_engine::daemon::runtime::{DaemonContext, RemoveVaultError};
use meari_engine::lock::vault_locked;

use crate::paths::StatePathError;
use crate::rules::remote::remote_vaults;
use crate::rules::vault::{self as rules, RegisterError, VaultPathError};

use super::errors::ApiFailure;
use super::extract::{ApiJson, ApiPath};
use super::inbox::read_issues;
use super::{WebContext, WebState};

pub(super) async fn status(
    State(state): State<Arc<WebState>>,
) -> Result<Json<DaemonStatusResponse>, ApiFailure> {
    load_status(state).await.map(|(status, _)| Json(status))
}

pub(super) async fn load_status(
    state: Arc<WebState>,
) -> Result<(DaemonStatusResponse, Vec<InboxIssue>), ApiFailure> {
    let daemon = state.daemon()?;
    tokio::task::spawn_blocking(move || match daemon {
        Some(daemon) => read_status(&state.context, &daemon),
        None => read_setup_status(&state.context),
    })
    .await
    .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The status task failed."))?
}

fn read_setup_status(
    context: &WebContext,
) -> Result<(DaemonStatusResponse, Vec<InboxIssue>), ApiFailure> {
    let counts = context.inbox.issue_counts().map_err(|_| {
        ApiFailure::new(
            ApiErrorCode::Internal,
            "The issue counts could not be read.",
        )
    })?;
    Ok((
        DaemonStatusResponse {
            daemon_state: DaemonState::SetupRequired,
            unresolved_issue_count: 0,
            latest_issue_id: counts.latest_issue_id,
            active_transfers: ActiveTransfers::default(),
            vaults: Vec::new(),
        },
        Vec::new(),
    ))
}

fn read_status(
    context: &WebContext,
    daemon: &DaemonContext,
) -> Result<(DaemonStatusResponse, Vec<InboxIssue>), ApiFailure> {
    let counts = context.inbox.issue_counts().map_err(|_| {
        ApiFailure::new(
            ApiErrorCode::Internal,
            "The issue counts could not be read.",
        )
    })?;
    let issues = read_issues(context, false)?;
    let vaults = read_vaults(context, daemon, &issues)?;
    let active_transfers = daemon.transfers.active();
    let status = DaemonStatusResponse {
        daemon_state: daemon_state(&vaults, counts.unresolved, active_transfers),
        unresolved_issue_count: counts.unresolved,
        latest_issue_id: counts.latest_issue_id,
        active_transfers,
        vaults,
    };
    Ok((status, issues))
}

fn daemon_state(
    vaults: &[VaultStatusDto],
    unresolved_issue_count: usize,
    active_transfers: ActiveTransfers,
) -> DaemonState {
    if unresolved_issue_count > 0 || vaults.iter().any(|vault| vault.state == VaultState::Hold) {
        DaemonState::AttentionRequired
    } else if active_transfers.uploading > 0
        || active_transfers.downloading > 0
        || vaults
            .iter()
            .any(|vault| vault.state == VaultState::Syncing)
    {
        DaemonState::Syncing
    } else {
        DaemonState::Idle
    }
}

pub(super) async fn list(
    State(state): State<Arc<WebState>>,
) -> Result<Json<VaultListResponse>, ApiFailure> {
    let vaults = load_vaults(state).await?;
    Ok(Json(VaultListResponse { vaults }))
}

pub(super) async fn load_vaults(state: Arc<WebState>) -> Result<Vec<VaultStatusDto>, ApiFailure> {
    let daemon = state.require_daemon()?;
    tokio::task::spawn_blocking(move || {
        let issues = read_issues(&state.context, false)?;
        read_vaults(&state.context, &daemon, &issues)
    })
    .await
    .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The vault listing task failed."))?
}

fn read_vaults(
    context: &WebContext,
    daemon: &DaemonContext,
    issues: &[InboxIssue],
) -> Result<Vec<VaultStatusDto>, ApiFailure> {
    let vaults = read_registrations(context)?;
    let holds = hold_issue_ids(issues);
    vaults
        .into_iter()
        .map(|vault| vault_status_dto(&daemon.state_dir, vault, &holds))
        .collect()
}

fn read_registrations(context: &WebContext) -> Result<Vec<VaultRecord>, ApiFailure> {
    context
        .index
        .list_vaults()
        .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The vault list could not be read."))
}

pub(super) async fn list_remote(
    State(state): State<Arc<WebState>>,
) -> Result<Json<RemoteVaultListResponse>, ApiFailure> {
    let vaults = load_remote_vaults(state).await?;
    Ok(Json(RemoteVaultListResponse { vaults }))
}

pub(super) async fn load_remote_vaults(
    state: Arc<WebState>,
) -> Result<Vec<RemoteVaultDto>, ApiFailure> {
    let daemon = state.require_daemon()?;
    let objects = daemon
        .engine
        .store
        .list("vaults/")
        .await
        .map_err(|error| remote_list_error(&error))?;
    let registrations = Arc::clone(&state);
    let local = tokio::task::spawn_blocking(move || read_registrations(&registrations.context))
        .await
        .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The vault listing task failed."))??;
    Ok(remote_vaults(&objects, &local, &daemon.remote))
}

fn remote_list_error(error: &StorageError) -> ApiFailure {
    let (code, message) = match error {
        StorageError::Unauthorized(_) => (
            ApiErrorCode::Internal,
            "The remote storage rejected authentication.",
        ),
        StorageError::NotFound
        | StorageError::PreconditionFailed
        | StorageError::TransientNetwork(_)
        | StorageError::Other(_) => (
            ApiErrorCode::Unavailable,
            "The remote vault list could not be read. Try again.",
        ),
    };
    ApiFailure::new(code, message)
}

fn hold_issue_ids(issues: &[InboxIssue]) -> HashMap<&str, i64> {
    let mut holds = HashMap::new();
    for issue in issues {
        if issue.kind == IssueKind::MassChangeHold && issue.resolution.is_none() {
            holds
                .entry(issue.vault_id.as_str())
                .or_insert(issue.issue_id);
        }
    }
    holds
}

fn vault_status_dto(
    state_dir: &Path,
    vault: VaultRecord,
    holds: &HashMap<&str, i64>,
) -> Result<VaultStatusDto, ApiFailure> {
    let state = if vault.state == VaultState::Hold {
        VaultState::Hold
    } else if vault_locked(state_dir, &vault.vault_id).map_err(|_| {
        ApiFailure::new(
            ApiErrorCode::Internal,
            "The vault lock could not be checked.",
        )
    })? {
        VaultState::Syncing
    } else {
        VaultState::Synced
    };
    let hold_issue_id = holds.get(vault.vault_id.as_str()).copied();
    Ok(VaultStatusDto {
        vault_id: vault.vault_id,
        local_path: vault.local_path,
        state,
        last_synced_at_ms: vault.last_synced_at_ms,
        last_error: vault.last_error,
        watch_error: vault.watch_error,
        hold_issue_id,
    })
}

pub(super) async fn connect(
    State(state): State<Arc<WebState>>,
    ApiJson(request): ApiJson<ConnectVaultRequest>,
) -> Result<(StatusCode, Json<VaultStatusDto>), ApiFailure> {
    let vault = connect_vault(state, request).await?;
    Ok((StatusCode::CREATED, Json(vault)))
}

pub(super) async fn connect_vault(
    state: Arc<WebState>,
    request: ConnectVaultRequest,
) -> Result<VaultStatusDto, ApiFailure> {
    let daemon = state.require_daemon()?;
    tokio::task::spawn_blocking(move || register_vault(&state.context, &daemon, &request))
        .await
        .map_err(|_| {
            ApiFailure::new(
                ApiErrorCode::Internal,
                "The vault registration task failed.",
            )
        })?
}

fn register_vault(
    context: &WebContext,
    daemon: &DaemonContext,
    request: &ConnectVaultRequest,
) -> Result<VaultStatusDto, ApiFailure> {
    validate_id(&request.vault_id)?;
    let path = Path::new(&request.local_path);
    if !path.is_absolute() {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "The local path must be absolute.",
        ));
    }
    let local_path = rules::validate_local_path(path).map_err(|error| vault_path_error(&error))?;
    let state_dir = &daemon.state_dir;
    rules::validate_state_dir(state_dir, Path::new(&local_path))
        .map_err(|error| state_path_error(&error))?;
    rules::register_with_filter(
        context.index.as_ref(),
        &request.vault_id,
        &local_path,
        &daemon.remote,
        request.use_default_filter,
    )
    .map_err(|error| registration_error(&error))?;
    if let Err(error) = daemon
        .filter_cache
        .refresh_from_index(context.index.as_ref(), &request.vault_id)
    {
        tracing::debug!(
            vault_id = %request.vault_id,
            %error,
            "Could not refresh the filter cache after vault registration"
        );
    }
    let vault = context
        .index
        .get_vault(&request.vault_id)
        .map_err(|_| {
            ApiFailure::new(
                ApiErrorCode::Internal,
                "The registered vault could not be read.",
            )
        })?
        .ok_or_else(|| {
            ApiFailure::new(
                ApiErrorCode::Internal,
                "The registered vault could not be found.",
            )
        })?;
    let issues = read_issues(context, false)?;
    vault_status_dto(state_dir, vault, &hold_issue_ids(&issues))
}

fn vault_path_error(error: &VaultPathError) -> ApiFailure {
    let message = match error {
        VaultPathError::Empty => "The local path is required.",
        VaultPathError::Resolve(_) | VaultPathError::Metadata(_) => {
            "The local path could not be read."
        }
        VaultPathError::NotDirectory => "The local path must be a directory.",
        VaultPathError::NotAbsolute(_) => "The local path must resolve to an absolute path.",
        VaultPathError::NonUtf8(_) => "The local path must resolve to a valid UTF-8 path.",
    };
    ApiFailure::new(ApiErrorCode::BadRequest, message)
}

fn state_path_error(error: &StatePathError) -> ApiFailure {
    let message = match error {
        StatePathError::Resolve { .. } => "The state directory could not be resolved.",
        StatePathError::InsideVault => "The state directory must be outside the vault.",
    };
    ApiFailure::new(ApiErrorCode::BadRequest, message)
}

fn registration_error(error: &RegisterError) -> ApiFailure {
    let (code, message) = match error {
        RegisterError::Conflict(_) => (
            ApiErrorCode::VaultConflict,
            "The vault ID or path conflicts with a registered vault.",
        ),
        RegisterError::InvalidPath(_) => (ApiErrorCode::BadRequest, "The vault path is invalid."),
        RegisterError::Index(_) => (
            ApiErrorCode::Internal,
            "The state database could not register the vault.",
        ),
    };
    ApiFailure::new(code, message)
}

pub(super) async fn disconnect(
    State(state): State<Arc<WebState>>,
    ApiPath(vault_id): ApiPath<String>,
) -> Result<StatusCode, ApiFailure> {
    disconnect_vault(&state, &vault_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn disconnect_vault(state: &WebState, vault_id: &str) -> Result<(), ApiFailure> {
    let daemon = state.require_daemon()?;
    validate_id(vault_id)?;
    daemon
        .removals
        .remove(vault_id)
        .await
        .map_err(|error| removal_error(&error))
}

fn validate_id(vault_id: &str) -> Result<(), ApiFailure> {
    rules::validate_id(vault_id).map_err(|_| {
        ApiFailure::new(
            ApiErrorCode::BadRequest,
            "The vault ID must use 1 to 64 characters from a-z, 0-9, _ and -.",
        )
    })
}

fn removal_error(error: &RemoveVaultError) -> ApiFailure {
    let (code, message) = match error {
        RemoveVaultError::NotFound(_) => (ApiErrorCode::NotFound, "The vault is not registered."),
        RemoveVaultError::LoopDidNotStop(_) => (
            ApiErrorCode::Unavailable,
            "The vault's sync did not stop in time. Try again.",
        ),
        RemoveVaultError::LockBusy(_) => (
            ApiErrorCode::Unavailable,
            "The vault is in use by another meari process. Try again.",
        ),
        RemoveVaultError::InProgress(_) => (
            ApiErrorCode::Unavailable,
            "The vault is already being disconnected. Try again later.",
        ),
        RemoveVaultError::ShuttingDown => (
            ApiErrorCode::Unavailable,
            "The daemon is shutting down. Try again after it restarts.",
        ),
        RemoveVaultError::Lock(_) => (
            ApiErrorCode::Internal,
            "The vault lock could not be acquired.",
        ),
        RemoveVaultError::Index(_) => (
            ApiErrorCode::Internal,
            "The vault registration could not be removed.",
        ),
    };
    ApiFailure::new(code, message)
}
