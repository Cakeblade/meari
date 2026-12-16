//! JSON endpoints for listing and restoring the remote trash.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use meari_core::api::{
    ApiErrorCode, RestoreItemResult, RestoreItemStatus, RestoreTrashRequest, RestoreTrashResponse,
    TrashItemDto, TrashItemRef, TrashListResponse,
};
use meari_core::model::TrashEntry;
use meari_core::storage::StorageError;
use meari_engine::restore::{RestoreError, RestoreItem, RestoreOptions, RestoreStatus, TrashRef};
use serde::Deserialize;
use tokio::sync::OwnedSemaphorePermit;

use crate::rules::trash as rules;

use super::WebState;
use super::errors::ApiFailure;
use super::extract::{ApiJson, ApiPath, ApiQuery, query_dir, query_limit};

const LIST_STORAGE_ERROR: &str = "The remote storage could not be read.";
const RESTORE_STORAGE_ERROR: &str = "A remote storage error occurred. The trash may have changed. Read the trash list again to check.";
pub(super) const MAX_RESTORE_ITEMS: usize = 1_000;

#[derive(Deserialize)]
pub(super) struct ListParams {
    #[serde(default)]
    dir: String,
    limit: Option<String>,
}

pub(super) async fn list(
    State(state): State<Arc<WebState>>,
    ApiPath(vault_id): ApiPath<String>,
    ApiQuery(params): ApiQuery<ListParams>,
) -> Result<Json<TrashListResponse>, ApiFailure> {
    load_trash(&state, vault_id, params).await.map(Json)
}

pub(super) async fn load_trash(
    state: &WebState,
    vault_id: String,
    params: ListParams,
) -> Result<TrashListResponse, ApiFailure> {
    let daemon = state.require_daemon()?;
    let dir = query_dir(&params.dir)?;
    let limit = query_limit(params.limit.as_deref(), 200, 1_000)?;
    let _permit = acquire_trash(state).await?;
    let listing = daemon
        .engine
        .list_trash(&vault_id, &daemon.remote)
        .await
        .map_err(|error| trash_error(&error, LIST_STORAGE_ERROR))?;
    let selected = rules::select(&listing.entries, &dir, limit);
    Ok(TrashListResponse {
        vault_id,
        dir,
        total_count: selected.total_count,
        total_bytes: selected.total_bytes(),
        matched_count: selected.matched_count,
        items: selected.items.into_iter().map(trash_item).collect(),
    })
}

fn trash_item(entry: &TrashEntry) -> TrashItemDto {
    TrashItemDto {
        original_parent: entry.original_parent.clone(),
        original_name: entry.original_name.clone(),
        hash_short: entry.blob_hash.short_hex(),
        size: entry.size,
        deleted_at_ms: entry.deleted_at_ms,
    }
}

pub(super) async fn restore(
    State(state): State<Arc<WebState>>,
    ApiPath(vault_id): ApiPath<String>,
    ApiJson(request): ApiJson<RestoreTrashRequest>,
) -> Result<Json<RestoreTrashResponse>, ApiFailure> {
    restore_items(state, vault_id, request.items)
        .await
        .map(Json)
}

pub(super) async fn restore_items(
    state: Arc<WebState>,
    vault_id: String,
    items: Vec<TrashItemRef>,
) -> Result<RestoreTrashResponse, ApiFailure> {
    state.require_daemon()?;
    if !(1..=MAX_RESTORE_ITEMS).contains(&items.len()) {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "A restore request must contain 1 to 1,000 items.",
        ));
    }
    let tasks = state.context.tasks.clone();
    tasks
        .spawn(restore_batch(state, vault_id, items))
        .await
        .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The trash restore task failed."))?
}

async fn restore_batch(
    state: Arc<WebState>,
    vault_id: String,
    items: Vec<TrashItemRef>,
) -> Result<RestoreTrashResponse, ApiFailure> {
    let context = &state.context;
    let daemon = state.require_daemon()?;
    let _permit = tokio::select! {
        biased;
        () = context.shutdown.cancelled() => {
            Err(trash_error(&RestoreError::Cancelled, RESTORE_STORAGE_ERROR))
        }
        permit = acquire_trash(&state) => permit,
    }?;
    let targets: Vec<TrashRef> = items.into_iter().map(trash_ref).collect();
    let options = RestoreOptions {
        device_name: daemon.device_name.clone(),
        remote: daemon.remote.clone(),
    };
    let report = daemon
        .engine
        .restore_from_trash(&vault_id, &options, &targets, &context.shutdown)
        .await
        .map_err(|error| trash_error(&error, RESTORE_STORAGE_ERROR))?;
    if report
        .items
        .iter()
        .any(|item| matches!(item.status, RestoreStatus::Restored { .. }))
    {
        daemon.poll_requests.request(&vault_id);
    }
    Ok(RestoreTrashResponse {
        vault_id,
        results: report.items.into_iter().map(restore_result).collect(),
    })
}

fn trash_ref(item: TrashItemRef) -> TrashRef {
    TrashRef {
        original_parent: item.original_parent,
        original_name: item.original_name,
        deleted_at_ms: item.deleted_at_ms,
    }
}

fn restore_result(result: RestoreItem) -> RestoreItemResult {
    let (status, path) = match result.status {
        RestoreStatus::Restored { key } => (RestoreItemStatus::Restored, Some(key.to_rel_path())),
        RestoreStatus::AlreadyPresent { key } => {
            (RestoreItemStatus::AlreadyPresent, Some(key.to_rel_path()))
        }
        RestoreStatus::PathBlocked { key } => (
            RestoreItemStatus::RestorePathBlocked,
            Some(key.to_rel_path()),
        ),
        RestoreStatus::NotFound => (RestoreItemStatus::NotFound, None),
        RestoreStatus::BlobMissing => (RestoreItemStatus::BlobMissing, None),
    };
    RestoreItemResult {
        item: TrashItemRef {
            original_parent: result.target.original_parent,
            original_name: result.target.original_name,
            deleted_at_ms: result.target.deleted_at_ms,
        },
        status,
        path,
    }
}

async fn acquire_trash(state: &WebState) -> Result<OwnedSemaphorePermit, ApiFailure> {
    Arc::clone(&state.trash_semaphore)
        .acquire_owned()
        .await
        .map_err(|_| {
            ApiFailure::new(
                ApiErrorCode::Internal,
                "The trash operation could not be started.",
            )
        })
}

fn trash_error(error: &RestoreError, storage_message: &str) -> ApiFailure {
    let (code, message) = match error {
        RestoreError::VaultNotFound(_) => (ApiErrorCode::NotFound, "The vault was not found."),
        RestoreError::RemoteMismatch { .. } => (
            ApiErrorCode::RemoteMismatch,
            "The vault belongs to a different remote.",
        ),
        RestoreError::Storage(StorageError::Unauthorized(_)) => (
            ApiErrorCode::Internal,
            "The remote storage rejected authentication.",
        ),
        RestoreError::Storage(_) => (ApiErrorCode::Unavailable, storage_message),
        RestoreError::Codec(_) => (
            ApiErrorCode::Internal,
            "The remote manifest could not be processed.",
        ),
        RestoreError::Index(_) => (ApiErrorCode::Internal, "The local index could not be read."),
        RestoreError::InvalidDeviceName { .. } => {
            (ApiErrorCode::Internal, "The daemon device name is invalid.")
        }
        RestoreError::CommitContention { .. } => (
            ApiErrorCode::Unavailable,
            "The remote manifest kept changing. Try the restore again.",
        ),
        RestoreError::Cancelled => (
            ApiErrorCode::Unavailable,
            "The trash restore was cancelled because the daemon is shutting down.",
        ),
    };
    ApiFailure::new(code, message)
}
