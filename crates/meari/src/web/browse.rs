//! JSON endpoints for browsing and searching the local state index.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use meari_core::api::{
    ApiErrorCode, DirEntryDto, DirListingResponse, SearchEntryDto, SearchResponse,
};
use meari_core::index::{SearchQuery, StateIndex};
use meari_core::model::{EntryRecord, TaggedHash, split_rel_path};
use serde::Deserialize;

use super::WebState;
use super::errors::ApiFailure;
use super::extract::{ApiPath, ApiQuery, query_dir, query_limit};

#[derive(Deserialize)]
pub(super) struct DirParams {
    #[serde(default)]
    dir: String,
}

pub(super) async fn entries(
    State(state): State<Arc<WebState>>,
    ApiPath(vault_id): ApiPath<String>,
    ApiQuery(params): ApiQuery<DirParams>,
) -> Result<Json<DirListingResponse>, ApiFailure> {
    state.require_daemon()?;
    load_entries(state, vault_id, params).await.map(Json)
}

pub(super) async fn load_entries(
    state: Arc<WebState>,
    vault_id: String,
    params: DirParams,
) -> Result<DirListingResponse, ApiFailure> {
    let dir = query_dir(&params.dir)?;
    tokio::task::spawn_blocking(move || list_dir(state.context.index.as_ref(), vault_id, dir))
        .await
        .map_err(|_| {
            ApiFailure::new(ApiErrorCode::Internal, "The directory listing task failed.")
        })?
}

pub(super) fn list_root_entries(
    index: &dyn StateIndex,
    vault_id: String,
) -> Result<DirListingResponse, ApiFailure> {
    list_dir(index, vault_id, String::new())
}

fn list_dir(
    index: &dyn StateIndex,
    vault_id: String,
    dir: String,
) -> Result<DirListingResponse, ApiFailure> {
    require_vault(index, &vault_id)?;
    let parent_dir = if let Some(key) = split_rel_path(&dir) {
        let folder = index
            .get_entry(&vault_id, &key.parent_dir, &key.name)
            .map_err(|_| {
                ApiFailure::new(ApiErrorCode::Internal, "The folder could not be read.")
            })?;
        if folder.is_none_or(|entry| !entry.is_dir) {
            return Err(ApiFailure::new(
                ApiErrorCode::NotFound,
                "The folder was not found.",
            ));
        }
        Some(key.parent_dir)
    } else {
        None
    };
    let entries = index.list_dir(&vault_id, &dir).map_err(|_| {
        ApiFailure::new(
            ApiErrorCode::Internal,
            "The directory entries could not be read.",
        )
    })?;
    Ok(DirListingResponse {
        vault_id,
        current_dir: dir,
        parent_dir,
        items: entries.into_iter().map(dir_entry).collect(),
    })
}

fn dir_entry(entry: EntryRecord) -> DirEntryDto {
    let hash_short = if entry.is_dir {
        None
    } else {
        entry.base_hash.as_ref().map(TaggedHash::short_hex)
    };
    DirEntryDto {
        name: entry.name,
        is_dir: entry.is_dir,
        status: entry.status,
        hash_short,
        size: entry.size,
        mtime_ms: entry.mtime_ns.div_euclid(1_000_000),
    }
}

#[derive(Deserialize)]
pub(super) struct SearchParams {
    #[serde(default)]
    q: String,
    limit: Option<String>,
}

pub(super) async fn search(
    State(state): State<Arc<WebState>>,
    ApiPath(vault_id): ApiPath<String>,
    ApiQuery(params): ApiQuery<SearchParams>,
) -> Result<Json<SearchResponse>, ApiFailure> {
    state.require_daemon()?;
    load_search(state, vault_id, params).await.map(Json)
}

pub(super) async fn load_search(
    state: Arc<WebState>,
    vault_id: String,
    params: SearchParams,
) -> Result<SearchResponse, ApiFailure> {
    let limit = query_limit(params.limit.as_deref(), 50, 500)?;
    let keyword = params.q.trim();
    if keyword.is_empty() {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "A search term is required.",
        ));
    }
    let keyword = keyword.to_owned();
    tokio::task::spawn_blocking(move || {
        search_names(state.context.index.as_ref(), vault_id, keyword, limit)
    })
    .await
    .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The search task failed."))?
}

fn search_names(
    index: &dyn StateIndex,
    vault_id: String,
    keyword: String,
    limit: usize,
) -> Result<SearchResponse, ApiFailure> {
    require_vault(index, &vault_id)?;
    let query = SearchQuery {
        keyword,
        limit: limit + 1,
    };
    let entries = index.search_by_name(&vault_id, &query).map_err(|_| {
        ApiFailure::new(
            ApiErrorCode::Internal,
            "The entry names could not be searched.",
        )
    })?;
    Ok(SearchResponse {
        vault_id,
        query: query.keyword,
        truncated: entries.len() > limit,
        items: entries.into_iter().take(limit).map(search_entry).collect(),
    })
}

fn search_entry(entry: EntryRecord) -> SearchEntryDto {
    SearchEntryDto {
        parent_dir: entry.parent_dir,
        name: entry.name,
        is_dir: entry.is_dir,
        status: entry.status,
        size: entry.size,
        mtime_ms: entry.mtime_ns.div_euclid(1_000_000),
    }
}

fn require_vault(index: &dyn StateIndex, vault_id: &str) -> Result<(), ApiFailure> {
    let vault = index
        .get_vault(vault_id)
        .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The vault could not be read."))?;
    if vault.is_none() {
        return Err(ApiFailure::new(
            ApiErrorCode::NotFound,
            "The vault was not found.",
        ));
    }
    Ok(())
}
