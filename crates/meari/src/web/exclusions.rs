//! JSON endpoints for per-vault exclusion rules and the default filter preset.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use meari_core::api::{
    ApiErrorCode, DefaultFilterRequest, ExclusionPatternRequest, VaultExclusionsResponse,
};
use meari_core::index::{IndexError, StateIndex};

use super::WebState;
use super::errors::ApiFailure;
use super::extract::{ApiJson, ApiPath};

pub(super) async fn list(
    State(state): State<Arc<WebState>>,
    ApiPath(vault_id): ApiPath<String>,
) -> Result<Json<VaultExclusionsResponse>, ApiFailure> {
    load_exclusions(state, vault_id).await.map(Json)
}

pub(super) async fn add(
    State(state): State<Arc<WebState>>,
    ApiPath(vault_id): ApiPath<String>,
    ApiJson(request): ApiJson<ExclusionPatternRequest>,
) -> Result<Json<VaultExclusionsResponse>, ApiFailure> {
    add_exclusion(state, vault_id, request.pattern)
        .await
        .map(Json)
}

pub(super) async fn remove(
    State(state): State<Arc<WebState>>,
    ApiPath(vault_id): ApiPath<String>,
    ApiJson(request): ApiJson<ExclusionPatternRequest>,
) -> Result<Json<VaultExclusionsResponse>, ApiFailure> {
    remove_exclusion(state, vault_id, request.pattern)
        .await
        .map(Json)
}

pub(super) async fn default_filter(
    State(state): State<Arc<WebState>>,
    ApiPath(vault_id): ApiPath<String>,
    ApiJson(request): ApiJson<DefaultFilterRequest>,
) -> Result<Json<VaultExclusionsResponse>, ApiFailure> {
    set_default_filter(state, vault_id, request.use_default_filter)
        .await
        .map(Json)
}

pub(super) async fn load_exclusions(
    state: Arc<WebState>,
    vault_id: String,
) -> Result<VaultExclusionsResponse, ApiFailure> {
    state.require_daemon()?;
    tokio::task::spawn_blocking(move || read_vault_filter(state.context.index.as_ref(), &vault_id))
        .await
        .map_err(|_| {
            ApiFailure::new(ApiErrorCode::Internal, "The exclusion listing task failed.")
        })?
}

pub(super) async fn add_exclusion(
    state: Arc<WebState>,
    vault_id: String,
    pattern: String,
) -> Result<VaultExclusionsResponse, ApiFailure> {
    update_exclusions(state, vault_id, move |index, id| {
        index.add_exclusion(id, &pattern)
    })
    .await
}

pub(super) async fn remove_exclusion(
    state: Arc<WebState>,
    vault_id: String,
    pattern: String,
) -> Result<VaultExclusionsResponse, ApiFailure> {
    update_exclusions(state, vault_id, move |index, id| {
        index.remove_exclusion(id, &pattern)
    })
    .await
}

pub(super) async fn set_default_filter(
    state: Arc<WebState>,
    vault_id: String,
    use_default_filter: bool,
) -> Result<VaultExclusionsResponse, ApiFailure> {
    update_exclusions(state, vault_id, move |index, id| {
        index.set_filter_preset(id, use_default_filter)
    })
    .await
}

async fn update_exclusions(
    state: Arc<WebState>,
    vault_id: String,
    write: impl FnOnce(&dyn StateIndex, &str) -> Result<(), IndexError> + Send + 'static,
) -> Result<VaultExclusionsResponse, ApiFailure> {
    let daemon = state.require_daemon()?;
    tokio::task::spawn_blocking(move || {
        let index = state.context.index.as_ref();
        write(index, &vault_id).map_err(|error| index_error(&error))?;

        if let Err(error) = daemon.filter_cache.refresh_from_index(index, &vault_id) {
            tracing::debug!(
                vault_id = %vault_id,
                %error,
                "Could not refresh the filter cache after updating exclusions"
            );
        }

        match index.vault_filter(&vault_id) {
            Ok(Some((vault, rules))) => {
                daemon.sync_requests.request(&vault_id);
                Ok(VaultExclusionsResponse {
                    vault_id: vault.vault_id,
                    use_default_filter: vault.filter_preset,
                    rules,
                })
            }
            Ok(None) => Err(ApiFailure::new(
                ApiErrorCode::NotFound,
                "The vault was not found.",
            )),
            Err(error) => {
                // The DB write already committed; wake the vault loop so it does not miss it.
                daemon.sync_requests.request(&vault_id);
                Err(index_error(&error))
            }
        }
    })
    .await
    .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The exclusion update task failed."))?
}

fn read_vault_filter(
    index: &dyn StateIndex,
    vault_id: &str,
) -> Result<VaultExclusionsResponse, ApiFailure> {
    match index.vault_filter(vault_id) {
        Ok(Some((vault, rules))) => Ok(VaultExclusionsResponse {
            vault_id: vault.vault_id,
            use_default_filter: vault.filter_preset,
            rules,
        }),
        Ok(None) => Err(ApiFailure::new(
            ApiErrorCode::NotFound,
            "The vault was not found.",
        )),
        Err(error) => Err(index_error(&error)),
    }
}

fn index_error(error: &IndexError) -> ApiFailure {
    match error {
        IndexError::InvalidExclusionRule(err) => {
            ApiFailure::new(ApiErrorCode::BadRequest, err.to_string())
        }
        IndexError::ExclusionLimitExceeded { limit, .. } => ApiFailure::new(
            ApiErrorCode::BadRequest,
            format!("At most {limit} exclusion rules are allowed per vault."),
        ),
        IndexError::VaultNotFound(_) => {
            ApiFailure::new(ApiErrorCode::NotFound, "The vault was not found.")
        }
        IndexError::VaultAlreadyExists(_)
        | IndexError::OverlappingVaultPath(_)
        | IndexError::InvalidVaultPath(_)
        | IndexError::IssueNotFound(_)
        | IndexError::IssueClosed { .. }
        | IndexError::IssueActionNotAllowed { .. }
        | IndexError::Backend(_) => ApiFailure::new(
            ApiErrorCode::Internal,
            "The vault exclusions could not be updated.",
        ),
    }
}
